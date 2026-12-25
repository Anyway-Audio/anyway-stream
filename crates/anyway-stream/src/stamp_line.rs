// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! When a sound card's blocks were captured, from stamps that may be late.
//!
//! A block is stamped by the thread that takes it: the time it reads, less
//! what the card says has waited. A thread held off between the two stamps
//! the block late by as long, and nothing ever stamps it early. The card's
//! frames are the better clock from one block to the next, so the stamps are
//! held against a line: the block before, and its frames.
//!
//! * The line is the earliest the stamps allow. It goes down with an earlier
//!   one at once, and up each [`RISE_NS`] by as much as every stamp of that
//!   time was after it: the card's drift, to 1000 ppm and over. So stamps
//!   that are late do not carry it along while one in that time is not.
//! * A block's time is its stamp, and [`CLOSE_NS`] after the line at most: what
//!   late stamps can add to the mean.
//! * A stamp more than [`DOUBT_NS`] off the line is not believed, and its
//!   block follows the one before. The blocks after it say what it was: one
//!   back at the line, and it was late; or [`AGREE`] that agree with each other
//!   to [`DOUBT_NS`], over [`CONFIRM_NS`], and the card did lose or gain frames, or the clock did
//!   jump: the line steps there. Blocks that stay off it and do not agree
//!   are believed after [`GIVE_IN_NS`], at the one nearest the line.
//!
//! So a real step is followed 30 ms after it with blocks of 10 ms or less, with
//! longer ones at the fourth, and 250 ms after it (or at the next block)
//! where the stamps are too rough to agree.

/// More than this off the line is in doubt.
pub(crate) const DOUBT_NS: i64 = 1_000_000;
/// The most a stamp that is not in doubt counts for after the line.
const CLOSE_NS: i64 = 250_000;
/// The line rises once in this long. A card 1000 ppm slow, the most a playout steers out, is 0.2 ms
/// off it by the next time at most, under [`CLOSE_NS`], so its stamps still count as they are.
const RISE_NS: i64 = 100_000_000;
/// So many blocks off the line that agree are a step,
const AGREE: u32 = 4;
/// over at least this long.
const CONFIRM_NS: i64 = 30_000_000;
/// Off the line for this long is a step in any case.
const GIVE_IN_NS: i64 = 250_000_000;

/// Blocks off the line, to one side, and not one on it since the first.
#[derive(Clone, Copy, Debug)]
struct Off {
    /// By the line, when the first of them was captured.
    since_ns: i64,
    /// The least off, and how many agree with it.
    by_ns: i64,
    agree: u32,
    blocks: u64,
}

/// What came of the stamps so far.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Counts {
    pub late: u64,
    pub steps: u64,
}

/// See the [module](self).
#[derive(Debug)]
pub(crate) struct StampLine {
    rate: f64,
    /// Where the line has the last block, and its frames.
    last: Option<(i64, u32)>,
    off: Option<Off>,
    /// The least that a stamp was after the line since it last rose, and the time since then.
    after: Option<(i64, i64)>,
    /// The blocks on the line, up to [`AGREE`]: until then it may have begun at a late stamp,
    /// and an earlier one is where it begins.
    begun: u32,
    pub counts: Counts,
}

impl StampLine {
    pub fn new(rate: u32) -> StampLine {
        StampLine {
            rate: f64::from(rate.max(1)),
            last: None,
            off: None,
            after: None,
            begun: 0,
            counts: Counts::default(),
        }
    }

    /// A block of `frames` whose first was captured at `stamp_ns`, as far as the card's thread
    /// can say: when it was.
    pub fn block(&mut self, stamp_ns: i64, frames: u32) -> i64 {
        let Some((before_ns, before)) = self.last else {
            self.last = Some((stamp_ns, frames));
            return stamp_ns;
        };
        let passed_ns = (f64::from(before) * 1e9 / self.rate).round() as i64;
        let due_ns = before_ns.saturating_add(passed_ns);
        let off_ns = stamp_ns.saturating_sub(due_ns);
        let begins = self.begun < AGREE && off_ns < -DOUBT_NS;
        let line_ns = if begins {
            self.begun = 0;
            (self.off, self.after) = (None, None);
            stamp_ns
        } else if off_ns.saturating_abs() <= DOUBT_NS {
            self.begun = (self.begun + 1).min(AGREE);
            if let Some(off) = self.off.take() {
                self.counts.late += off.blocks;
            }
            due_ns.saturating_add(self.moves(off_ns, passed_ns))
        } else {
            match self.doubt(due_ns, off_ns) {
                None => {
                    self.last = Some((due_ns, frames));
                    return due_ns;
                }
                Some(by_ns) => {
                    self.after = None;
                    due_ns.saturating_add(by_ns)
                }
            }
        };
        self.last = Some((line_ns, frames));
        stamp_ns.min(line_ns.saturating_add(CLOSE_NS))
    }

    /// How far the line moves for a stamp in no doubt, `off_ns` off it, `passed_ns` after the block
    /// before.
    fn moves(&mut self, off_ns: i64, passed_ns: i64) -> i64 {
        if off_ns < 0 {
            self.after = None;
            return off_ns;
        }
        let (least, since) = self.after.unwrap_or((off_ns, 0));
        let (least, since) = (least.min(off_ns), since.saturating_add(passed_ns));
        if since < RISE_NS {
            self.after = Some((least, since));
            return 0;
        }
        self.after = None;
        least
    }

    /// A block `off_ns` off the line, which has it at `due_ns`: how far the line steps, if it does.
    fn doubt(&mut self, due_ns: i64, off_ns: i64) -> Option<i64> {
        let new = Off {
            since_ns: due_ns,
            by_ns: off_ns,
            agree: 1,
            blocks: 1,
        };
        let off = match self.off {
            Some(mut off) if (off.by_ns < 0) == (off_ns < 0) => {
                let agrees = off_ns.saturating_sub(off.by_ns).saturating_abs() <= DOUBT_NS;
                let nearer = off_ns.saturating_abs() < off.by_ns.saturating_abs();
                off.agree = match (agrees, nearer) {
                    (true, _) => off.agree + 1,
                    (false, true) => 1,
                    (false, false) => off.agree,
                };
                if nearer {
                    off.by_ns = off_ns;
                }
                off.blocks += 1;
                off
            }
            // To the other side: those before were not a step.
            Some(off) => {
                self.counts.late += off.blocks;
                new
            }
            None => new,
        };
        let for_ns = due_ns - off.since_ns;
        if (off.agree >= AGREE && for_ns >= CONFIRM_NS) || for_ns >= GIVE_IN_NS {
            self.off = None;
            self.counts.steps += 1;
            return Some(off.by_ns);
        }
        self.off = Some(off);
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: i64 = 1_000_000;

    /// A card of `rate` that is `ppm` fast, its blocks of `sizes` in turn.
    struct Card {
        line: StampLine,
        true_rate: f64,
        sizes: Vec<u32>,
        block: usize,
        now_ns: f64,
        seed: u64,
    }

    impl Card {
        fn new(rate: u32, ppm: f64, sizes: &[u32]) -> Card {
            Card {
                line: StampLine::new(rate),
                true_rate: f64::from(rate) * (1.0 + ppm * 1e-6),
                sizes: sizes.to_vec(),
                block: 0,
                now_ns: 5e9,
                seed: 7,
            }
        }

        /// The next block, stamped `late_ns` late: how far off the truth it is taken to be.
        fn stamp(&mut self, late_ns: i64) -> i64 {
            let frames = self.sizes[self.block % self.sizes.len()];
            self.block += 1;
            let truth = self.now_ns.round() as i64;
            self.now_ns += f64::from(frames) * 1e9 / self.true_rate;
            self.line.block(truth + late_ns, frames) - truth
        }

        /// 0 to `most` - 1.
        fn random(&mut self, most: i64) -> i64 {
            self.seed = self.seed.wrapping_mul(6_364_136_223_846_793_005) + 1;
            (self.seed >> 33) as i64 % most
        }
    }

    const RATES: [u32; 6] = [44_100, 48_000, 88_200, 96_000, 176_400, 192_000];

    /// Stamps late by up to 0.9 ms, every one of them, and one in ten by up to 20 ms, for a
    /// minute, then none: what is taken for the truth is 0.3 ms off it on the whole at most (the
    /// stamps themselves: 1.3 ms), whichever way the card drifts.
    #[test]
    fn the_mean_does_not_wander_with_the_lateness() {
        for rate in RATES {
            for ppm in [-200.0, 0.0, 200.0] {
                let ms = rate / 1_000;
                let mut card = Card::new(rate, ppm, &[10 * ms, 7 * ms + 3, 512]);
                for _ in 0..100 {
                    card.stamp(0);
                }
                let (mut worst, mut sum) = (0, 0);
                let from = card.now_ns;
                let mut n = 0;
                while card.now_ns - from < 60e9 {
                    let late = match card.random(10) {
                        0 => card.random(20 * MS),
                        _ => card.random(900_000),
                    };
                    let off = card.stamp(late);
                    worst = worst.max(off.abs());
                    sum += off;
                    n += 1;
                }
                let what = format!("{rate} Hz, {ppm} ppm: worst {worst} ns, mean {}", sum / n);
                assert!(worst < 800_000 && sum / n < 300_000, "{what}");
                assert_eq!(card.line.counts.steps, 0, "{what}");
                assert!(card.line.counts.late > 100, "{what}");
                assert!(card.stamp(0).abs() < 100_000, "{what}");
            }
        }
    }

    /// Exact stamps are given back as they came, at the most drift a playout steers out too.
    #[test]
    fn a_drifting_card_is_followed_to_the_nanosecond() {
        for rate in RATES {
            for ppm in [-1_000.0, -50.0, 50.0, 1_000.0] {
                let mut card = Card::new(rate, ppm, &[480, 64, 1_024, 1]);
                for _ in 0..20_000 {
                    assert!(card.stamp(0).abs() <= 1);
                }
                assert_eq!(card.line.counts, Counts::default());
            }
        }
    }

    /// The card lost frames or gave too many, the clock jumped, the machine slept: believed at the
    /// fourth block and 30 ms at the soonest, and at that one, once.
    #[test]
    fn a_real_step_is_followed_in_time() {
        for by_ms in [-3_600_000, -22, -3, 2, 22, 500, 3_600_000] {
            for (block, within_ms) in [(48, 31), (480, 31), (1_024, 65), (4_800, 301)] {
                let mut card = Card::new(48_000, 40.0, &[block]);
                (0..50).for_each(|_| assert!(card.stamp(0).abs() <= 1));
                let from = card.now_ns;
                card.now_ns += (by_ms * MS) as f64;
                let begun = card.now_ns;
                while card.stamp(0).abs() > 1_000 {
                    assert!(card.now_ns - begun < 1e9, "{by_ms} ms, {block}: never");
                }
                let took = card.now_ns - begun - f64::from(block) / 48e-6;
                assert!(
                    took <= (within_ms * MS) as f64,
                    "{by_ms} ms, {block}: {took} ns"
                );
                assert!(from != begun);
                (0..500).for_each(|_| assert!(card.stamp(0).abs() <= 1));
                let counts = card.line.counts;
                assert_eq!((counts.steps, counts.late), (1, 0), "{by_ms} ms, {block}");
            }
        }
    }

    /// A step while the stamps are so late and rough that they never agree: in 250 ms or little more.
    #[test]
    fn a_real_step_under_load_is_followed_too() {
        let mut card = Card::new(48_000, 0.0, &[480]);
        (0..50).for_each(|_| assert!(card.stamp(0).abs() <= 1));
        card.now_ns += 22e6;
        let begun = card.now_ns;
        while card.line.counts.steps == 0 {
            let late = card.random(40 * MS);
            card.stamp(late);
        }
        assert!(card.now_ns - begun <= 270e6);
    }

    /// It began at a late stamp: the next one that is not says where it is, and that is no step.
    #[test]
    fn a_first_block_that_is_late_holds_nothing_up() {
        let mut card = Card::new(48_000, 0.0, &[480]);
        assert_eq!(card.stamp(9 * MS), 9 * MS);
        for _ in 0..100 {
            assert_eq!(card.stamp(0), 0);
        }
        assert_eq!(card.line.counts, Counts::default());
    }

    #[test]
    fn stamps_at_the_ends_of_time_do_not_overflow() {
        let mut line = StampLine::new(0);
        for stamp in [i64::MIN, i64::MAX, 0, i64::MIN, i64::MAX, i64::MAX] {
            for frames in [0, u32::MAX, 1] {
                line.block(stamp, frames);
            }
        }
    }
}
