// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! RTP sequence numbers: what was lost, what came late, what came twice,
//! and where the numbering began again. RFC 3550 Appendix A.1 and A.3
//! give the reckoning; a far jump is told apart here, as loss or as a
//! restart, by the RTP timestamp and the time gone.

#[allow(unused_imports)]
use alloc::{
    boxed::Box,
    format,
    string::{String, ToString},
    vec,
    vec::Vec,
};
use serde::{Deserialize, Serialize};

/// How far behind the newest sequence number a packet may come and still
/// be told from one seen before.
const WINDOW: u16 = 4096;
/// The jump ahead beyond which the numbering may have restarted (RFC
/// 3550 A.1's `MAX_DROPOUT`): from here on the timestamp and the time
/// gone decide between a loss and a restart.
const MAX_DROPOUT: u16 = 3000;
/// In-order packets before the time between them is known well enough
/// to hold a far jump's time gone against.
const INTERVALS_MIN: u64 = 4;
/// The time gone over a far jump may differ from what its packets would
/// take by this much, and by half as much again, and still be a loss.
const GAP_SLACK_NS: f64 = 50e6;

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
    /// The newest packet's RTP timestamp and when it came.
    newest_at: (u32, i64),
    /// The timestamp step from a packet to the next in order.
    step: Option<u32>,
    /// The time between packets in order: their sum and count.
    in_order_ns: f64,
    in_order: u64,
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
            newest_at: (0, 0),
            step: None,
            in_order_ns: 0.0,
            in_order: 0,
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

    /// Whether a jump of `ahead` sequence numbers to a packet stamped
    /// `timestamp` that came at `arrival_ns` is the same run of packets
    /// with that many less one lost: its timestamp is that many packets
    /// on, and so is the time gone.
    fn continues(&self, ahead: u16, timestamp: u32, arrival_ns: i64) -> bool {
        let Some(step) = self.step else {
            return false;
        };
        let (newest_timestamp, newest_ns) = self.newest_at;
        if timestamp.wrapping_sub(newest_timestamp) != u32::from(ahead).wrapping_mul(step) {
            return false;
        }
        if self.in_order < INTERVALS_MIN {
            return false;
        }
        let expected = self.in_order_ns / self.in_order as f64 * f64::from(ahead);
        let gone = arrival_ns.saturating_sub(newest_ns) as f64;
        (gone - expected).abs() <= GAP_SLACK_NS + expected / 2.0
    }

    /// Takes the packet numbered `seq`, stamped `timestamp`, that came at
    /// `arrival_ns`.
    pub(crate) fn packet(&mut self, seq: u16, timestamp: u32, arrival_ns: i64) -> Arrival {
        let Some(newest) = self.newest else {
            self.newest = Some(seq);
            self.newest_at = (timestamp, arrival_ns);
            self.mark(seq);
            self.report.expected = 1;
            return Arrival::InOrder;
        };
        let ahead = seq.wrapping_sub(newest);
        if ahead == 0 {
            self.report.duplicates += 1;
            return Arrival::Duplicate;
        }
        let behind = newest.wrapping_sub(seq);
        let far = ahead >= MAX_DROPOUT && behind >= WINDOW;
        if ahead < MAX_DROPOUT || (far && self.continues(ahead, timestamp, arrival_ns)) {
            // Every number stepped over is missing until it comes.
            if ahead >= WINDOW {
                self.seen.fill(0);
            } else {
                let mut s = newest.wrapping_add(1);
                while s != seq {
                    self.clear(s);
                    s = s.wrapping_add(1);
                }
            }
            self.mark(seq);
            self.newest = Some(seq);
            self.report.expected += u64::from(ahead);
            let missing = ahead - 1;
            if missing == 0 {
                self.step = Some(timestamp.wrapping_sub(self.newest_at.0));
                self.in_order_ns += arrival_ns.saturating_sub(self.newest_at.1) as f64;
                self.in_order += 1;
            }
            self.newest_at = (timestamp, arrival_ns);
            if missing == 0 {
                return Arrival::InOrder;
            }
            self.report.lost += u64::from(missing);
            self.report.gaps += 1;
            self.report.longest_gap = self.report.longest_gap.max(u64::from(missing));
            return Arrival::AfterGap(missing);
        }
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
        // Far from the newest either way, and not the same run of packets
        // further on: a sender that began again.
        self.seen.fill(0);
        self.mark(seq);
        self.newest = Some(seq);
        self.newest_at = (timestamp, arrival_ns);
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

    const MS: i64 = 1_000_000;

    /// Packets of 48 frames, 1 ms apart, numbered as given.
    fn run(seqs: &[u16]) -> SequenceReport {
        let mut s = Sequence::default();
        for (i, q) in seqs.iter().enumerate() {
            s.packet(*q, u32::from(*q).wrapping_mul(48), i as i64 * MS);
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
    fn a_far_jump_whose_timestamps_do_not_follow_is_a_restart_and_not_a_loss() {
        // The numbering and the timestamps both begin again elsewhere.
        let mut s = Sequence::default();
        let mut at = 0;
        for (q, ts) in [
            (100u16, 4800u32),
            (101, 4848),
            (40000, 9_000_000),
            (40001, 9_000_048),
        ] {
            assert_ne!(s.packet(q, ts, at), Arrival::Duplicate);
            at += MS;
        }
        let r = s.report();
        assert_eq!((r.restarts, r.lost, r.expected), (1, 0, 4));
        // A sender whose timestamps are PTP time begins again with a new
        // random sequence number half a second later: the timestamps
        // went on by the time gone, the sequence number did not.
        let mut s = Sequence::default();
        s.packet(100, 4800, 0);
        s.packet(101, 4848, MS);
        let arrival = s.packet(20_000, 4848 + 500 * 48, 501 * MS);
        assert_eq!(arrival, Arrival::Restart);
        assert_eq!((s.report().restarts, s.report().lost), (1, 0));
    }

    #[test]
    fn a_long_loss_is_loss_when_the_timestamps_and_the_time_gone_agree() {
        // 3500 packets (3.5 s) lost in a row: the next packet's timestamp
        // is 3501 packets on and it comes 3.501 s later.
        let mut s = Sequence::default();
        for i in 0..10u16 {
            s.packet(i, u32::from(i) * 48, i64::from(i) * MS);
        }
        let arrival = s.packet(9 + 3501, (9 + 3501) * 48, (9 + 3501) * MS);
        assert_eq!(arrival, Arrival::AfterGap(3500));
        let r = s.report();
        assert_eq!(
            (r.restarts, r.lost, r.gaps, r.longest_gap),
            (0, 3500, 1, 3500)
        );
        assert_eq!(r.expected, 10 + 3501);
        // And more than half the sequence space: 40 000 packets.
        let mut s = Sequence::default();
        for i in 0..10u16 {
            s.packet(i, u32::from(i) * 48, i64::from(i) * MS);
        }
        let arrival = s.packet(40_010, 40_010 * 48, 40_010 * MS);
        assert_eq!(arrival, Arrival::AfterGap(40_000));
        assert_eq!((s.report().restarts, s.report().lost), (0, 40_000));
        // The same numbers arriving at once are not a loss of 3.5 s.
        let mut s = Sequence::default();
        for i in 0..10u16 {
            s.packet(i, u32::from(i) * 48, i64::from(i) * MS);
        }
        let arrival = s.packet(9 + 3501, (9 + 3501) * 48, 10 * MS);
        assert_eq!(arrival, Arrival::Restart);
    }
}
