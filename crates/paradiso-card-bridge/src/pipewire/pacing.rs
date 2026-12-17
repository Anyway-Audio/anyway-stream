// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The Linux bridge host's timing, pure: its cycle and margins at a rate
//! ([`CardTiming`]), which pass starts a cycle ([`Cycler`]), where each
//! cycle's audio goes in the card's frames ([`Cursor`]), and the cycle to
//! force in a graph at another rate ([`quantum_for`]). Built and tested
//! everywhere; the host itself needs PipeWire.

use crate::rules::CardFormat;

/// The host's cycle, in packets of a millisecond (as AES67 counts one at
/// the rate: 48 frames at 44.1 and 48 kHz): 5 ms, as `receive --card` and
/// `send --card` default to.
pub(crate) const CYCLE_PACKETS: u32 = 5;

/// The host's cycle and margins at a rate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CardTiming {
    /// Frames in one of the engine's 1 ms packets at the rate.
    pub(crate) packet: u32,
    /// Frames in one of the card's cycles: [`CYCLE_PACKETS`] packets.
    pub(crate) cycle: u32,
    /// How far ahead of the card's present frame its inputs are written,
    /// and how far behind it its outputs are read
    /// ([`CardIo::input_lead`](crate::line::CardIo::input_lead),
    /// [`CardIo::output_lag`](crate::line::CardIo::output_lag)): a cycle
    /// and two packets each way (Linux sketch §2). A cycle hands programs
    /// recording frames `[c, c + cycle)` when it starts at frame `c`, up to
    /// a pass late, written by the pass before; programs playing hand over
    /// the same frames when the cycle ends, read a pass after.
    pub(crate) margin: u32,
}

impl CardTiming {
    /// At `rate` Hz (one a stream is sent at; another is taken as 48 kHz's
    /// packet).
    pub(crate) fn at(rate: u32) -> CardTiming {
        let packet = CardFormat::new(rate, 1000)
            .map(CardFormat::packet_frames)
            .unwrap_or(48);
        let cycle = CYCLE_PACKETS * packet;
        CardTiming {
            packet,
            cycle,
            margin: cycle + 2 * packet,
        }
    }
}

/// Which of the engine's passes starts one of the card's cycles. The card's
/// frame count is the line the bridge publishes, so a cycle starts on the
/// first pass at or after its first frame: up to a pass late, never early.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Cycler {
    /// The first frame of the next cycle, once one has started.
    next: Option<u64>,
    /// Times the cycles were started afresh from the present frame.
    rejoined: u64,
}

impl Cycler {
    /// The card's present frame (from its line) at a pass: the first frame
    /// of the cycle to start now, if one is due. Far behind (a stall of
    /// more than four cycles) or ahead of the present (a line that moved
    /// back) the cycles start afresh from the present frame, counted.
    pub(crate) fn due(&mut self, present: f64, cycle: u32) -> Option<u64> {
        if present.is_nan() || present < 0.0 || cycle == 0 {
            return None;
        }
        let now = present as u64;
        let cycle = cycle as u64;
        let next = match self.next {
            None => now,
            Some(next) if now >= next + 4 * cycle || now + cycle < next => {
                self.rejoined += 1;
                now
            }
            Some(next) => next,
        };
        if now < next {
            self.next = Some(next);
            return None;
        }
        self.next = Some(next + cycle);
        Some(next)
    }

    /// Times the cycles were started afresh.
    #[cfg(test)]
    pub(crate) fn rejoined(&self) -> u64 {
        self.rejoined
    }
}

/// Where each cycle's audio goes in the card's frames, on PipeWire's data
/// thread: from the cycle's first frame while PipeWire hands over a whole
/// cycle (its graph at the card's rate), and from where the last block
/// ended while it hands over a little more or less (its converter, at
/// another rate), so that each frame is handed over once, in order, until
/// that drifts a cycle from the cycle's own frames, when it starts again
/// from them (counted).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Cursor {
    next: Option<u64>,
    rejoined: u64,
}

impl Cursor {
    /// A block of `frames` in the cycle that started at `cycle_frame`, a
    /// cycle being `cycle` frames: the card frame it starts at.
    pub(crate) fn take(&mut self, cycle_frame: u64, frames: u32, cycle: u32) -> u64 {
        let at = match self.next {
            Some(next) if next.abs_diff(cycle_frame) <= cycle as u64 => next,
            Some(_) => {
                self.rejoined += 1;
                cycle_frame
            }
            None => cycle_frame,
        };
        self.next = Some(at + frames as u64);
        at
    }

    /// Times the blocks started again from their cycle's frames.
    #[cfg(test)]
    pub(crate) fn rejoined(&self) -> u64 {
        self.rejoined
    }
}

/// The cycle to force (`node.force-quantum`, in the graph's frames) for a
/// card at `card_rate` whose cycle is `cycle` frames, in a graph at
/// `graph_rate` (0: not known yet): the card's cycle at its own rate or
/// before the graph's is known, otherwise the nearest number of the
/// graph's frames that lasts as long, at least one (as `paradiso-cli`'s
/// `ForcedCycle`).
pub(crate) fn quantum_for(card_rate: u32, cycle: u32, graph_rate: u32) -> u32 {
    if graph_rate == 0 || graph_rate == card_rate || card_rate == 0 {
        return cycle;
    }
    let card = card_rate as u64;
    ((cycle as u64 * graph_rate as u64 + card / 2) / card).max(1) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_cycle_is_five_packets_and_the_margins_a_cycle_and_two() {
        assert_eq!(
            CardTiming::at(48_000),
            CardTiming {
                packet: 48,
                cycle: 240,
                margin: 336
            }
        );
        assert_eq!(CardTiming::at(44_100).cycle, 240);
        assert_eq!(CardTiming::at(96_000).cycle, 480);
        assert_eq!(CardTiming::at(192_000).margin, 960 + 384);
        // Not a rate a stream is sent at: 48 kHz's packet.
        assert_eq!(CardTiming::at(12_345).packet, 48);
    }

    /// A cycle starts on the first pass at or after its first frame, each
    /// a cycle after the last; nothing between.
    #[test]
    fn a_cycle_starts_on_the_first_pass_at_or_after_its_frame() {
        let mut cycler = Cycler::default();
        assert_eq!(cycler.due(1000.4, 240), Some(1000));
        assert_eq!(cycler.due(1048.0, 240), None);
        assert_eq!(cycler.due(1239.9, 240), None);
        assert_eq!(cycler.due(1240.0, 240), Some(1240));
        // A pass late: still that cycle, and the next keeps its frame.
        assert_eq!(cycler.due(1500.0, 240), Some(1480));
        assert_eq!(cycler.due(1719.0, 240), None);
        assert_eq!(cycler.due(1720.0, 240), Some(1720));
        assert_eq!(cycler.rejoined(), 0);
    }

    /// Up to four cycles behind, the cycles catch up one a pass; beyond,
    /// or when the line moved back, they start afresh, counted.
    #[test]
    fn far_behind_or_ahead_the_cycles_start_afresh() {
        let mut cycler = Cycler::default();
        assert_eq!(cycler.due(0.0, 100), Some(0));
        // 3.99 cycles late: caught up one a pass.
        assert_eq!(cycler.due(499.0, 100), Some(100));
        assert_eq!(cycler.due(499.0, 100), Some(200));
        assert_eq!(cycler.rejoined(), 0);
        // Four cycles late: afresh.
        assert_eq!(cycler.due(700.0, 100), Some(700));
        assert_eq!(cycler.rejoined(), 1);
        // Back by less than a cycle: waited for.
        assert_eq!(cycler.due(701.0, 100), None);
        // The line moved back more than a cycle: afresh.
        assert_eq!(cycler.due(699.0, 100), Some(699));
        assert_eq!(cycler.rejoined(), 2);
        assert_eq!(cycler.due(798.0, 100), None);
        assert_eq!(cycler.due(799.0, 100), Some(799));
        // No frame yet, or no cycle.
        assert_eq!(Cycler::default().due(-1.0, 100), None);
        assert_eq!(Cycler::default().due(f64::NAN, 100), None);
        assert_eq!(Cycler::default().due(5.0, 0), None);
    }

    /// At the card's rate a whole cycle goes at the cycle's frames; at
    /// another, block after block, until that drifts a cycle away.
    #[test]
    fn a_block_goes_at_its_cycle_or_after_the_last() {
        let mut cursor = Cursor::default();
        assert_eq!(cursor.take(1000, 240, 240), 1000);
        assert_eq!(cursor.take(1240, 240, 240), 1240);
        assert_eq!(cursor.take(1480, 240, 240), 1480);
        // A converter asking 221 then 220 frames a cycle: in order.
        let mut cursor = Cursor::default();
        let mut cycle = 0;
        let mut at = Vec::new();
        for frames in [221, 220, 221, 220] {
            at.push(cursor.take(cycle, frames, 240));
            cycle += 240;
        }
        assert_eq!(at, [0, 221, 441, 662]);
        assert_eq!(cursor.rejoined(), 0);
        // Drifted more than a cycle: from the cycle's frames again.
        let mut cursor = Cursor::default();
        cursor.take(0, 100, 240);
        assert_eq!(cursor.take(240, 100, 240), 100);
        assert_eq!(cursor.rejoined(), 0);
        assert_eq!(cursor.take(480, 100, 240), 480);
        assert_eq!(cursor.rejoined(), 1);
    }

    #[test]
    fn the_quantum_lasts_the_cards_cycle_in_the_graphs_frames() {
        assert_eq!(quantum_for(48_000, 240, 0), 240);
        assert_eq!(quantum_for(48_000, 240, 48_000), 240);
        assert_eq!(quantum_for(44_100, 240, 48_000), 261);
        assert_eq!(quantum_for(96_000, 480, 48_000), 240);
        assert_eq!(quantum_for(192_000, 1, 44_100), 1);
    }
}
