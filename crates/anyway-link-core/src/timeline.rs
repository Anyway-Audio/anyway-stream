// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! RTP sequence numbers and timestamps as packet numbers that do not wrap.
//!
//! A link's sender puts the same number of frames in every packet and moves
//! the sequence number by one with each, whether or not it could be sent.
//! So a packet's place in the stream follows from its timestamp (good for
//! half a day of silence at 48 kHz) and must agree with its sequence number.
//! A packet where they disagree, or fall between packets, begins a new
//! stream.

/// See the module's text.
#[derive(Debug, Clone)]
pub struct Timeline {
    frames: i64,
    /// A packet: its sequence number, its timestamp and its number.
    known: Option<(u16, u32, i64)>,
}

/// Where a packet belongs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place {
    /// The stream's first packet, or the first of a stream that began again:
    /// packet 0.
    Begins,
    /// This packet of the stream; later ones have higher numbers.
    At(i64),
}

impl Timeline {
    /// For packets of `frames` frames each.
    pub fn new(frames: u16) -> Timeline {
        Timeline {
            frames: frames as i64,
            known: None,
        }
    }

    /// Forgets the stream: the next packet begins one.
    pub fn reset(&mut self) {
        self.known = None;
    }

    /// Takes a packet's header.
    pub fn place(&mut self, sequence: u16, timestamp: u32) -> Place {
        if let Some((known_sequence, known_timestamp, known)) = self.known {
            let moved = timestamp.wrapping_sub(known_timestamp) as i32 as i64;
            let packets = moved / self.frames;
            if moved % self.frames == 0 && packets as u16 == sequence.wrapping_sub(known_sequence) {
                let number = known + packets;
                if packets > 0 {
                    self.known = Some((sequence, timestamp, number));
                }
                return Place::At(number);
            }
        }
        self.known = Some((sequence, timestamp, 0));
        Place::Begins
    }

    /// The packet that holds `timestamp`, which may be one not yet heard,
    /// and the frame within it.
    pub fn holding(&self, timestamp: u32) -> Option<(i64, u32)> {
        let (_, known_timestamp, known) = self.known?;
        let moved = timestamp.wrapping_sub(known_timestamp) as i32 as i64;
        Some((
            known + moved.div_euclid(self.frames),
            moved.rem_euclid(self.frames) as u32,
        ))
    }

    /// The sequence number of a packet.
    pub fn sequence(&self, number: i64) -> Option<u16> {
        let (sequence, _, known) = self.known?;
        Some(sequence.wrapping_add((number - known) as u16))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_run_on_through_both_wraps() {
        let mut line = Timeline::new(48);
        let (s0, t0) = (65_530u16, u32::MAX - 100 * 48 + 1);
        assert_eq!(line.place(s0, t0), Place::Begins);
        for n in 1..200_000i64 {
            let place = line.place(s0.wrapping_add(n as u16), t0.wrapping_add(n as u32 * 48));
            assert_eq!(place, Place::At(n));
        }
        assert_eq!(
            line.sequence(199_999),
            Some(s0.wrapping_add(199_999u32 as u16))
        );
        assert_eq!(line.sequence(0), Some(s0));
    }

    #[test]
    fn a_late_packet_and_a_long_gap_are_placed() {
        let mut line = Timeline::new(48);
        line.place(100, 4_800);
        assert_eq!(line.place(110, 5_280), Place::At(10));
        assert_eq!(line.place(105, 5_040), Place::At(5));
        // A gap of more packets than sequence numbers.
        let gap = 100_000u32;
        assert_eq!(
            line.place(110u16.wrapping_add(gap as u16), 5_280 + gap * 48),
            Place::At(10 + gap as i64)
        );
    }

    #[test]
    fn a_header_that_does_not_agree_begins_again() {
        let mut line = Timeline::new(48);
        line.place(100, 4_800);
        assert_eq!(line.place(101, 9_600), Place::Begins);
        assert_eq!(line.place(102, 9_648), Place::At(1));
        assert_eq!(line.place(103, 9_700), Place::Begins);
    }

    #[test]
    fn a_timestamp_is_found_in_its_packet_heard_or_not() {
        let mut line = Timeline::new(48);
        assert_eq!(line.holding(0), None);
        line.place(100, 4_800);
        assert_eq!(line.holding(4_800), Some((0, 0)));
        assert_eq!(line.holding(4_799), Some((-1, 47)));
        assert_eq!(line.holding(4_900), Some((2, 4)));
    }
}
