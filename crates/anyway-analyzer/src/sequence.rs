// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! RTP sequence numbers: what was lost, what came late, what came twice.

use serde::{Deserialize, Serialize};

/// How far behind the newest sequence number a packet may come and still
/// be told from one seen before; also the jump ahead beyond which the
/// numbering is taken to have restarted (RFC 3550 A.1 uses 3000 for the
/// latter, `MAX_DROPOUT`).
const WINDOW: u16 = 4096;
const MAX_DROPOUT: u16 = 3000;

/// What a stream's sequence numbers say.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[non_exhaustive]
pub struct SequenceReport {
    /// Packets expected from the first to the newest sequence number.
    pub expected: u64,
    /// Sequence numbers that never came.
    pub lost: u64,
    /// Packets that came after a later one (each came, so none is lost).
    pub reordered: u64,
    /// Packets that came again.
    pub duplicates: u64,
    /// How many times one or more sequence numbers in a row were missing
    /// when the next packet came.
    pub gaps: u64,
    /// The most sequence numbers missing in a row.
    pub longest_gap: u64,
    /// How many times the numbering jumped as a restarted sender's does.
    pub restarts: u64,
}

#[derive(Debug, Clone)]
pub(crate) struct Sequence {
    newest: Option<u16>,
    /// One bit for each of the last [`WINDOW`] sequence numbers.
    seen: Box<[u64; (WINDOW / 64) as usize]>,
    report: SequenceReport,
}

/// What one packet was.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Arrival {
    /// The first, or the next in order.
    InOrder,
    /// In order after this many missing.
    AfterGap(u16),
    /// One that was missing, now here.
    Late,
    /// Seen before.
    Duplicate,
    /// The numbering restarted here.
    Restart,
}

impl Default for Sequence {
    fn default() -> Self {
        Sequence {
            newest: None,
            seen: Box::new([0; (WINDOW / 64) as usize]),
            report: SequenceReport::default(),
        }
    }
}

impl Sequence {
    fn bit(seq: u16) -> (usize, u64) {
        let i = seq % WINDOW;
        (usize::from(i / 64), 1 << (i % 64))
    }

    fn mark(&mut self, seq: u16) {
        let (word, bit) = Self::bit(seq);
        self.seen[word] |= bit;
    }

    fn clear(&mut self, seq: u16) {
        let (word, bit) = Self::bit(seq);
        self.seen[word] &= !bit;
    }

    fn was_seen(&self, seq: u16) -> bool {
        let (word, bit) = Self::bit(seq);
        self.seen[word] & bit != 0
    }

    pub(crate) fn packet(&mut self, seq: u16) -> Arrival {
        let Some(newest) = self.newest else {
            self.newest = Some(seq);
            self.mark(seq);
            self.report.expected = 1;
            return Arrival::InOrder;
        };
        let ahead = seq.wrapping_sub(newest);
        if ahead == 0 {
            self.report.duplicates += 1;
            return Arrival::Duplicate;
        }
        if ahead < MAX_DROPOUT {
            // Every number stepped over is missing until it comes.
            let mut s = newest.wrapping_add(1);
            while s != seq {
                self.clear(s);
                s = s.wrapping_add(1);
            }
            self.mark(seq);
            self.newest = Some(seq);
            self.report.expected += u64::from(ahead);
            let missing = ahead - 1;
            if missing == 0 {
                return Arrival::InOrder;
            }
            self.report.lost += u64::from(missing);
            self.report.gaps += 1;
            self.report.longest_gap = self.report.longest_gap.max(u64::from(missing));
            return Arrival::AfterGap(missing);
        }
        let behind = newest.wrapping_sub(seq);
        if behind < WINDOW {
            if self.was_seen(seq) {
                self.report.duplicates += 1;
                return Arrival::Duplicate;
            }
            self.mark(seq);
            self.report.lost = self.report.lost.saturating_sub(1);
            self.report.reordered += 1;
            return Arrival::Late;
        }
        // Far from the newest either way: a sender that began again.
        self.seen.fill(0);
        self.mark(seq);
        self.newest = Some(seq);
        self.report.expected += 1;
        self.report.restarts += 1;
        Arrival::Restart
    }

    pub(crate) fn report(&self) -> SequenceReport {
        self.report
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(seqs: &[u16]) -> SequenceReport {
        let mut s = Sequence::default();
        for q in seqs {
            s.packet(*q);
        }
        s.report()
    }

    #[test]
    fn in_order_across_the_wrap_loses_nothing() {
        let r = run(&[65534, 65535, 0, 1, 2]);
        assert_eq!(
            (r.expected, r.lost, r.reordered, r.duplicates),
            (5, 0, 0, 0)
        );
    }

    #[test]
    fn a_gap_is_lost_until_it_comes_late() {
        let r = run(&[10, 11, 14, 15]);
        assert_eq!((r.lost, r.gaps, r.longest_gap), (2, 1, 2));
        let r = run(&[10, 11, 14, 12, 15, 13]);
        assert_eq!((r.expected, r.lost, r.reordered), (6, 0, 2));
        assert_eq!((r.gaps, r.longest_gap), (1, 2));
    }

    #[test]
    fn a_packet_seen_twice_is_a_duplicate_whenever_it_comes() {
        let r = run(&[1, 2, 2, 3, 1]);
        assert_eq!((r.duplicates, r.lost, r.reordered), (2, 0, 0));
    }

    #[test]
    fn a_far_jump_is_a_restart_and_not_a_loss() {
        let r = run(&[100, 101, 40000, 40001]);
        assert_eq!((r.restarts, r.lost, r.expected), (1, 0, 4));
    }
}
