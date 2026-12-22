// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The receiving end's account of its packets: which are missing, when to
//! ask for them, which came back, and which were never heard.
//!
//! A gap may only be packets out of order. So a missing packet is asked for
//! once it has been missed for longer than packets here run out of order:
//! the time of three packets, or the longest such delay seen in the last
//! ten to twenty seconds and a quarter more. It is asked for again, several
//! times a round trip, until the answer could no longer come in time: a
//! request is small, and the line back loses packets in bursts too. The
//! sender answers only once a round trip ([`crate::history`]), so asking
//! often brings no more copies.
//!
//! The memory is a few bytes for each packet the buffer can hold, taken
//! when it is made.

use alloc::boxed::Box;
use alloc::vec;

use crate::{MS, SECOND};

/// How long the longest delay of a packet out of order is remembered, once
/// or twice this.
const ORDER_WINDOW_NS: i64 = 10 * SECOND;
/// Requests for one packet, at the most.
const MOST_ASKS: u8 = 250;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Slot {
    /// Not a packet of the stream (from before it began).
    Outside,
    Here,
    /// Here, and taken for a copy that was asked for.
    Copied,
    Missing,
    /// Its time to be played came and it was not here.
    Unheard,
}

/// What a packet that came was.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Came {
    /// The newest so far.
    New,
    /// Behind a later one, on its own: not in answer to a request.
    OutOfOrder,
    /// A copy that was asked for.
    Repair,
    /// Here already.
    Duplicate,
    /// Too old to have a place.
    TooOld,
}

/// What was counted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct Counts {
    /// Packets lost on the way: asked for, and not merely out of order, or
    /// never here at all.
    pub lost: u64,
    /// Of those, the ones a copy brought in time.
    pub repaired: u64,
    /// Packets not here when their time to be played came.
    pub unheard: u64,
    /// Runs of those: breaks in the audio.
    pub dropouts: u64,
    /// Packets asked for, each time counted.
    pub requests: u64,
    /// Packets asked for at least once.
    pub asked: u64,
    /// Packets that came out of order.
    pub out_of_order: u64,
    /// Packets that came twice.
    pub duplicates: u64,
}

/// When requests are made.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct Pace {
    /// The round trip.
    pub round_trip_ns: i64,
    /// From one request for a packet to the next.
    pub again_ns: i64,
    /// The longest a gap may stand before it is asked for, whatever the
    /// order packets come in: so that requests still have time to work.
    pub longest_wait_ns: i64,
}

impl Pace {
    /// These times.
    pub fn new(round_trip_ns: i64, again_ns: i64, longest_wait_ns: i64) -> Pace {
        Pace {
            round_trip_ns,
            again_ns,
            longest_wait_ns,
        }
    }
}

/// See the module's text.
#[derive(Debug)]
pub struct Repair {
    packet_ns: i64,
    slots: Box<[Slot]>,
    asks: Box<[u8]>,
    /// When each missing packet was missed, and when it was first asked for
    /// (once a copy came: when that did).
    missed_ns: Box<[i64]>,
    asked_ns: Box<[i64]>,
    /// The stream's first packet, and its newest.
    first: i64,
    newest: Option<i64>,
    missing: usize,
    /// The first packet whose time to be played has not come.
    playing: Option<i64>,
    /// Whether the last packet played was not here.
    in_dropout: bool,
    /// The longest a packet came behind its gap: in this window, and in
    /// the one before.
    disorder: (i64, i64),
    disorder_since: i64,
    counts: Counts,
}

impl Repair {
    /// For a buffer of `packets` packets (rounded up to a power of two) of
    /// `packet_ns` each.
    pub fn new(packets: usize, packet_ns: i64) -> Repair {
        let slots = packets.max(64).next_power_of_two();
        Repair {
            packet_ns,
            slots: vec![Slot::Outside; slots].into(),
            asks: vec![0; slots].into(),
            missed_ns: vec![0; slots].into(),
            asked_ns: vec![0; slots].into(),
            first: 0,
            newest: None,
            missing: 0,
            playing: None,
            in_dropout: false,
            disorder: (0, 0),
            disorder_since: i64::MIN,
            counts: Counts::default(),
        }
    }

    /// The memory it holds, in bytes.
    pub fn memory(&self) -> usize {
        self.slots.len() * (size_of::<Slot>() + 1 + 2 * size_of::<i64>())
    }

    /// Forgets the stream, and keeps the counts and what it knows of the
    /// path.
    pub fn reset(&mut self) {
        self.slots.fill(Slot::Outside);
        self.newest = None;
        self.missing = 0;
        self.playing = None;
        self.in_dropout = false;
    }

    /// What was counted.
    pub fn counts(&self) -> Counts {
        self.counts
    }

    /// The newest packet that came.
    pub fn newest(&self) -> Option<i64> {
        self.newest
    }

    /// Whether any packet is missing and not given up.
    pub fn is_missing_any(&self) -> bool {
        self.missing > 0
    }

    /// How long packets out of order have come behind their gap, lately.
    pub fn disorder_ns(&self) -> i64 {
        self.disorder.0.max(self.disorder.1)
    }

    fn slot(&self, number: i64) -> usize {
        number as usize & (self.slots.len() - 1)
    }

    /// Takes a packet, by its number in the stream.
    pub fn came(&mut self, number: i64, now_ns: i64, round_trip_ns: i64) -> Came {
        let span = self.slots.len() as i64;
        let Some(newest) = self.newest else {
            (self.first, self.newest) = (number, Some(number));
            let at = self.slot(number);
            self.slots[at] = Slot::Here;
            return Came::New;
        };
        if number > newest {
            if number - newest >= span {
                // Longer than the buffer: nothing in it is worth asking for.
                self.slots.fill(Slot::Outside);
                self.missing = 0;
            } else {
                for gap in newest + 1..=number {
                    let at = self.slot(gap);
                    self.missing -= (self.slots[at] == Slot::Missing) as usize;
                    // Played already, while nothing came.
                    let played = self.playing.is_some_and(|playing| gap < playing);
                    self.slots[at] = if played { Slot::Unheard } else { Slot::Missing };
                    self.missing += !played as usize;
                    self.asks[at] = 0;
                    self.missed_ns[at] = now_ns;
                    self.asked_ns[at] = i64::MIN;
                }
            }
            let at = self.slot(number);
            self.missing -= (self.slots[at] == Slot::Missing) as usize;
            self.slots[at] = Slot::Here;
            if self
                .playing
                .is_some_and(|playing| (self.first..playing).contains(&number))
            {
                // Counted as lost when its time came; it was only late.
                self.counts.lost = self.counts.lost.saturating_sub(1);
            }
            self.newest = Some(number);
            return Came::New;
        }
        if newest - number >= span {
            return Came::TooOld;
        }
        let at = self.slot(number);
        match self.slots[at] {
            Slot::Outside => return Came::TooOld,
            Slot::Here => {
                self.counts.duplicates += 1;
                return Came::Duplicate;
            }
            Slot::Copied => {
                self.counts.duplicates += 1;
                if now_ns - self.asked_ns[at] >= round_trip_ns * 3 / 4 {
                    return Came::Duplicate;
                }
                // Copies come a round trip apart: one of these two was the
                // packet itself, long out of order. Waited for the next
                // time.
                self.slots[at] = Slot::Here;
                let behind = self.asked_ns[at] - self.missed_ns[at];
                self.disorder.0 = self.disorder.0.max(behind);
                self.counts.out_of_order += 1;
                self.counts.lost = self.counts.lost.saturating_sub(1);
                self.counts.repaired = self.counts.repaired.saturating_sub(1);
                return Came::Duplicate;
            }
            Slot::Missing => self.missing -= 1,
            Slot::Unheard => {}
        }
        let unheard = self.slots[at] == Slot::Unheard;
        self.slots[at] = Slot::Here;
        // The first request left when? An answer takes a round trip; one
        // that came much sooner was on its way already.
        let asked = self.asks[at] > 0;
        let behind = now_ns - self.missed_ns[at];
        let first_ask = self.asked_ns[at];
        if asked && now_ns - first_ask >= round_trip_ns / 2 {
            if !unheard {
                self.counts.lost += 1;
                self.counts.repaired += 1;
                self.slots[at] = Slot::Copied;
                self.asked_ns[at] = now_ns;
            }
            return Came::Repair;
        }
        if unheard {
            // Counted as lost when its time came; it was only late.
            self.counts.lost = self.counts.lost.saturating_sub(1);
        }
        self.counts.out_of_order += 1;
        self.disorder.0 = self.disorder.0.max(behind);
        Came::OutOfOrder
    }

    /// How long a gap stands before it is asked for.
    fn wait_ns(&self, pace: &Pace) -> i64 {
        let three = 3 * self.packet_ns;
        let learned = self.disorder_ns() * 5 / 4 + MS;
        let wait = if self.disorder_ns() > 0 {
            three.max(learned)
        } else {
            three
        };
        wait.min(pace.longest_wait_ns.max(three))
    }

    /// Notes which packet is due to be played now: the packets before it
    /// that are not here were not heard. `None` while nothing is played, or
    /// while the other end is known not to be sending.
    pub fn play(&mut self, now_ns: i64, playing: Option<i64>) {
        if self.disorder_since == i64::MIN || now_ns - self.disorder_since >= ORDER_WINDOW_NS {
            self.disorder = (0, self.disorder.0);
            self.disorder_since = now_ns;
        }
        let (Some(to), Some(newest)) = (playing, self.newest) else {
            // A dropout that a pause ends is the same one if it goes on after.
            self.playing = None;
            return;
        };
        let Some(from) = self.playing else {
            self.playing = Some(to);
            return;
        };
        if to <= from {
            // The delay grew: nothing is due twice.
            return;
        }
        let span = self.slots.len() as i64;
        // What was due before the stream began was never sent.
        for number in from.max(to - span).max(self.first)..to {
            let here = number <= newest && newest - number < span && {
                let at = self.slot(number);
                if self.slots[at] == Slot::Missing {
                    self.slots[at] = Slot::Unheard;
                    self.missing -= 1;
                }
                matches!(self.slots[at], Slot::Here | Slot::Copied)
            };
            if !here {
                self.counts.unheard += 1;
                self.counts.lost += 1;
                self.counts.dropouts += !self.in_dropout as u64;
            }
            self.in_dropout = !here;
        }
        self.playing = Some(to);
    }

    /// The packets to ask for now, oldest first, into `out`: how many.
    /// `due_ns` gives the time a packet is played, or `None` while nothing
    /// is.
    pub fn ask(
        &mut self,
        now_ns: i64,
        pace: &Pace,
        due_ns: impl Fn(i64) -> Option<i64>,
        out: &mut [i64],
    ) -> usize {
        let Some(newest) = self.newest else {
            return 0;
        };
        if self.missing == 0 {
            return 0;
        }
        let wait = self.wait_ns(pace);
        let mut count = 0;
        let mut left = self.missing;
        let oldest = (newest - self.slots.len() as i64 + 1).max(self.playing.unwrap_or(i64::MIN));
        // Newest first finds them soonest; asked for oldest first below.
        for number in (oldest..newest).rev() {
            if left == 0 {
                break;
            }
            let at = self.slot(number);
            if self.slots[at] != Slot::Missing {
                continue;
            }
            left -= 1;
            let asks = self.asks[at];
            let ready = if asks == 0 {
                now_ns - self.missed_ns[at] >= wait
            } else {
                now_ns - self.asked_ns[at] >= asks as i64 * pace.again_ns
            };
            let in_time = due_ns(number).is_none_or(|due| now_ns + pace.round_trip_ns < due);
            if !ready || !in_time || asks >= MOST_ASKS {
                continue;
            }
            if count == out.len() {
                break;
            }
            out[count] = number;
            count += 1;
            if asks == 0 {
                self.asked_ns[at] = now_ns;
                self.counts.asked += 1;
            }
            self.asks[at] = asks + 1;
        }
        self.counts.requests += count as u64;
        out[..count].reverse();
        count
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    const PACE: Pace = Pace {
        round_trip_ns: 40 * MS,
        again_ns: 50 * MS,
        longest_wait_ns: 100 * MS,
    };

    fn asked(repair: &mut Repair, now: i64, due: Option<i64>) -> Vec<i64> {
        let mut out = [0; 100];
        let count = repair.ask(now, &PACE, |n| due.map(|due| due + n * MS), &mut out);
        out[..count].to_vec()
    }

    /// Packets 0 to 9, less 4 and 5.
    fn gap() -> Repair {
        let mut repair = Repair::new(256, MS);
        for n in [0, 1, 2, 3, 6, 7, 8, 9] {
            assert_eq!(repair.came(n, n * MS, 40 * MS), Came::New);
        }
        repair
    }

    #[test]
    fn a_gap_is_asked_for_after_three_packets_and_again_each_pace() {
        let mut repair = gap();
        assert!(asked(&mut repair, 8 * MS, None).is_empty());
        assert_eq!(asked(&mut repair, 9 * MS, None), [4, 5]);
        assert!(asked(&mut repair, 50 * MS, None).is_empty());
        assert_eq!(asked(&mut repair, 59 * MS, None), [4, 5]);
        assert_eq!(repair.came(4, 60 * MS, 40 * MS), Came::Repair);
        assert_eq!(repair.came(4, 100 * MS, 40 * MS), Came::Duplicate);
        assert_eq!(asked(&mut repair, 109 * MS, None), [5]);
        let counts = repair.counts();
        assert_eq!((counts.lost, counts.repaired), (1, 1));
        assert_eq!((counts.asked, counts.requests), (2, 5));
    }

    #[test]
    fn nothing_is_asked_for_that_could_not_come_in_time() {
        let mut repair = gap();
        // Packet 4 is due at 50 ms and packet 5 at 51: at 10 ms a round
        // trip of 40 brings only 5.
        assert_eq!(asked(&mut repair, 10 * MS, Some(46 * MS)), [5]);
    }

    #[test]
    fn a_packet_out_of_order_is_not_lost_and_makes_the_next_wait_longer() {
        let mut repair = gap();
        assert_eq!(repair.came(4, 8 * MS, 40 * MS), Came::OutOfOrder);
        assert_eq!(repair.came(5, 26 * MS, 40 * MS), Came::OutOfOrder);
        assert_eq!(repair.counts().lost, 0);
        assert_eq!(repair.disorder_ns(), 20 * MS);
        repair.came(12, 30 * MS, 40 * MS);
        assert!(asked(&mut repair, 55 * MS, None).is_empty());
        assert_eq!(asked(&mut repair, 56 * MS, None), [10, 11]);
    }

    #[test]
    fn a_packet_too_soon_to_be_an_answer_was_out_of_order() {
        let mut repair = gap();
        assert_eq!(asked(&mut repair, 9 * MS, None), [4, 5]);
        assert_eq!(repair.came(4, 20 * MS, 40 * MS), Came::OutOfOrder);
        assert_eq!(repair.came(5, 50 * MS, 40 * MS), Came::Repair);
        assert_eq!(repair.counts().lost, 1);
    }

    #[test]
    fn a_packet_that_came_beside_its_copy_was_out_of_order() {
        let mut repair = gap();
        assert_eq!(asked(&mut repair, 9 * MS, None), [4, 5]);
        assert_eq!(repair.came(4, 40 * MS, 40 * MS), Came::Repair);
        assert_eq!(repair.came(5, 41 * MS, 40 * MS), Came::Repair);
        assert_eq!(repair.came(4, 50 * MS, 40 * MS), Came::Duplicate);
        assert_eq!(repair.disorder_ns(), 34 * MS);
        let counts = repair.counts();
        assert_eq!((counts.lost, counts.repaired), (1, 1));
        assert_eq!(counts.out_of_order, 1);
    }

    #[test]
    fn what_is_not_here_when_due_is_a_dropout_once() {
        let mut repair = gap();
        repair.play(10 * MS, Some(2));
        repair.play(11 * MS, Some(5));
        repair.play(12 * MS, Some(8));
        let counts = repair.counts();
        assert_eq!((counts.unheard, counts.dropouts, counts.lost), (2, 1, 2));
        assert!(!repair.is_missing_any());
        assert!(asked(&mut repair, 100 * MS, None).is_empty());
        // Too late to be heard: not a repair.
        assert_eq!(repair.came(5, 100 * MS, 40 * MS), Came::OutOfOrder);
        assert_eq!(repair.counts().repaired, 0);
    }

    #[test]
    fn a_packet_in_order_but_late_is_unheard_and_not_lost() {
        let mut repair = gap();
        repair.play(10 * MS, Some(8));
        repair.play(12 * MS, Some(12));
        assert_eq!(repair.counts().lost, 2);
        for number in 10..12 {
            assert_eq!(repair.came(number, 13 * MS, 40 * MS), Came::New);
        }
        let counts = repair.counts();
        assert_eq!((counts.lost, counts.unheard, counts.dropouts), (0, 2, 1));
    }

    #[test]
    fn a_line_cut_is_one_dropout_and_what_was_played_is_not_asked_for() {
        let mut repair = gap();
        repair.play(10 * MS, Some(6));
        repair.play(11 * MS, Some(10));
        repair.play(12 * MS, Some(20));
        repair.play(13 * MS, Some(30));
        assert_eq!(repair.counts().dropouts, 1);
        assert_eq!(repair.counts().unheard, 20);
        assert_eq!(repair.came(50, 14 * MS, 40 * MS), Came::New);
        assert_eq!(
            asked(&mut repair, 20 * MS, None),
            (30..50).collect::<Vec<_>>()
        );
    }

    #[test]
    fn a_gap_longer_than_the_buffer_is_not_asked_for() {
        let mut repair = gap();
        assert_eq!(repair.came(10_000, 20 * MS, 40 * MS), Came::New);
        assert!(!repair.is_missing_any());
        assert_eq!(repair.came(9, 21 * MS, 40 * MS), Came::TooOld);
    }

    #[test]
    fn a_pause_is_not_a_dropout() {
        let mut repair = gap();
        repair.play(9 * MS, Some(2));
        repair.play(10 * MS, Some(9));
        repair.play(11 * MS, None);
        repair.play(1_000 * MS, None);
        repair.play(1_001 * MS, Some(9));
        assert_eq!(repair.counts().dropouts, 1, "only the gap at 4 and 5");
    }

    #[test]
    fn what_was_due_before_the_stream_began_is_no_dropout() {
        let mut repair = gap();
        repair.play(0, Some(-100));
        repair.play(100 * MS, Some(3));
        assert_eq!(repair.counts().dropouts, 0);
    }

    #[test]
    fn a_dropout_that_outlasts_the_link_is_one() {
        let mut repair = gap();
        repair.play(9 * MS, Some(7));
        repair.play(20 * MS, Some(20));
        repair.play(21 * MS, None);
        repair.play(30 * MS, Some(30));
        repair.play(31 * MS, Some(31));
        assert_eq!(repair.counts().dropouts, 1);
    }

    #[test]
    fn the_count_of_missing_packets_is_never_wrong() {
        let mut repair = Repair::new(64, MS);
        let mut seed = 5u64;
        let mut number = 0i64;
        for step in 0..200_000i64 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            let roll = (seed >> 33) % 100;
            number += match roll {
                0..=79 => 1,
                80..=94 => (roll as i64) - 85,
                95..=98 => 20,
                _ => 100,
            };
            repair.came(number, step * MS, 10 * MS);
            if roll.is_multiple_of(3) {
                repair.play(step * MS, Some(number - 30));
            }
            asked(
                &mut repair,
                step * MS,
                Some(step * MS - number * MS + 40 * MS),
            );
            let missing = repair.slots.iter().filter(|s| **s == Slot::Missing).count();
            assert_eq!(missing, repair.missing, "step {step}");
        }
    }
}
