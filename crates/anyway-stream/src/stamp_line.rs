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
//!   block follows the one before. The blocks after it say what it was, and
//!   the two sides differ, as a stamp can be late and never early.
//!
//! **After the line**: late, or the card lost frames, or the clock jumped on.
//! One stamp back at the line (or before it) says late. The line steps to the
//! least late of them when [`AGREE`] agree with each other to [`DOUBT_NS`],
//! over [`CONFIRM_NS`]; or to the last ones in a row, when they do (a card
//! loses frames while its thread is held off, so the one before them was late
//! by another time). Sooner, as what a send holds runs out, those in a row are
//! believed over [`SAME_FOR_NS`] when they are over [`LARGE_NS`] off and agree
//! to [`SAME_NS`], after a time of [`CALM_NS`] with none off (a thread is hardly
//! ever held off twice for the same time); and after [`GIVE_IN_NS`] in any case.
//! Where that is seen to happen all the same (such a step is taken back within
//! [`TAKEN_BACK_NS`]), this input's are not believed sooner any more.
//!
//! **Before the line**: the card gave more frames, the clock was set back, or
//! the line stands on late stamps. Stamps at the line or after it say
//! nothing against that: they may be the late ones. So the line steps to the
//! earliest when [`AGREE`] agree with it over [`CONFIRM_NS`], and at the
//! latest after [`GIVE_IN_NS`]. Only where [`ALONE`] times as many are at the line are they
//! strays (a card that said now and then that too much waits): they are held for
//! more to come until [`STRAY_NS`], and then dropped.
//!
//! So with punctual stamps a real step is followed 30 ms after it with blocks
//! of 10 ms or less, with longer ones at the fourth, and one of over 8 ms
//! forward at the second (blocks of 8 ms or more, on a computer that was
//! not busy); and under any load after 250 ms, or at the next
//! punctual stamp after that.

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
/// Blocks in a row this far after the line,
const LARGE_NS: i64 = 8_000_000;
/// this close to each other,
const SAME_NS: u64 = 100_000;
/// over this long at least,
const SAME_FOR_NS: i64 = 8_000_000;
/// with none off the line for this long before them, are a step.
const CALM_NS: i64 = 500_000_000;
/// A step believed sooner than others that goes back by as much within this long was none.
const TAKEN_BACK_NS: i64 = 1_000_000_000;
/// This many times as many at the line as before it, and those before it are strays,
const ALONE: u32 = 10;
/// so long after the first of them.
const STRAY_NS: i64 = 1_000_000_000;

/// Blocks before the line. Those at it or after it meanwhile change nothing.
#[derive(Clone, Copy, Debug)]
struct Early {
    /// How long ago, by the frames, the first of them was.
    for_ns: i64,
    /// The earliest, how many agree with it, and how many blocks were at the line.
    by_ns: i64,
    agree: u32,
    on_line: u32,
    blocks: u32,
}

/// Blocks after the line, and not one on it since the first.
#[derive(Clone, Copy, Debug)]
struct Off {
    /// By the line, when the first of them was captured.
    since_ns: i64,
    /// The least off, and how many agree with it.
    by_ns: i64,
    agree: u32,
    blocks: u64,
    /// None was off the line for [`CALM_NS`] before.
    calm: bool,
    row: Row,
}

/// The last blocks in a row that agree with each other.
#[derive(Clone, Copy, Debug)]
struct Row {
    since_ns: i64,
    by_ns: i64,
    blocks: u32,
    /// They agree to [`SAME_NS`].
    same: bool,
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
    early: Option<Early>,
    /// How long no block has been off the line, up to [`CALM_NS`].
    calm_ns: i64,
    /// The least that a stamp was after the line since it last rose, and the time since then.
    after: Option<(i64, i64)>,
    /// The blocks on the line, up to [`AGREE`]: until then it may have begun at a late stamp,
    /// and an earlier one is where it begins.
    begun: u32,
    /// The last step believed sooner than others, and the time since then.
    soon: Option<(i64, i64)>,
    /// One was taken back: none is any more.
    never_soon: bool,
    pub counts: Counts,
}

impl StampLine {
    pub fn new(rate: u32) -> StampLine {
        StampLine {
            rate: f64::from(rate.max(1)),
            last: None,
            off: None,
            early: None,
            calm_ns: 0,
            after: None,
            begun: 0,
            soon: None,
            never_soon: false,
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
        if let Some(early) = &mut self.early {
            early.for_ns = early.for_ns.saturating_add(passed_ns);
        }
        if let Some((_, since_ns)) = &mut self.soon {
            *since_ns = since_ns.saturating_add(passed_ns);
            self.soon.take_if(|(_, since_ns)| *since_ns > TAKEN_BACK_NS);
        }
        let step = if begins {
            self.begun = 0;
            Some(off_ns)
        } else if off_ns < -DOUBT_NS {
            self.was_late();
            self.doubt_early(off_ns)
        } else if off_ns <= DOUBT_NS {
            self.begun = (self.begun + 1).min(AGREE);
            self.was_late();
            if let Some(early) = &mut self.early {
                early.on_line = early.on_line.saturating_add(1);
            }
            self.early_in_time()
        } else {
            let back = self.early_in_time();
            back.or_else(|| self.doubt(due_ns, off_ns))
        };
        let line_ns = if let Some(by_ns) = step {
            self.counts.steps += u64::from(!begins);
            if by_ns < 0 {
                // Late stamps take it back in parts.
                if let Some((left_ns, _)) = &mut self.soon {
                    *left_ns = left_ns.saturating_add(by_ns);
                    if *left_ns <= DOUBT_NS {
                        (self.soon, self.never_soon) = (None, true);
                    }
                }
            }
            (self.off, self.early, self.after) = (None, None, None);
            self.calm_ns = 0;
            due_ns.saturating_add(by_ns)
        } else if off_ns.saturating_abs() > DOUBT_NS || self.early.is_some() {
            self.calm_ns = 0;
            self.last = Some((due_ns, frames));
            return due_ns;
        } else {
            self.calm_ns = self.calm_ns.saturating_add(passed_ns).min(CALM_NS);
            due_ns.saturating_add(self.moves(off_ns, passed_ns))
        };
        self.last = Some((line_ns, frames));
        stamp_ns.min(line_ns.saturating_add(CLOSE_NS))
    }

    /// The blocks in doubt after the line were late.
    fn was_late(&mut self) {
        if let Some(off) = self.off.take() {
            self.counts.late += off.blocks;
        }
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

    /// A block `off_ns` before the line: how far the line steps, if it does.
    fn doubt_early(&mut self, off_ns: i64) -> Option<i64> {
        let early = self.early.get_or_insert(Early {
            for_ns: 0,
            by_ns: off_ns,
            agree: 0,
            on_line: 0,
            blocks: 0,
        });
        early.blocks = early.blocks.saturating_add(1);
        if off_ns < early.by_ns.saturating_sub(DOUBT_NS) {
            early.agree = 1;
        } else if off_ns <= early.by_ns.saturating_add(DOUBT_NS) {
            early.agree = early.agree.saturating_add(1);
        }
        early.by_ns = early.by_ns.min(off_ns);
        self.early_in_time()
    }

    /// How far back the line steps, if it is time. A stray is dropped.
    fn early_in_time(&mut self) -> Option<i64> {
        let early = self.early?;
        let agreed = early.agree >= AGREE && early.for_ns >= CONFIRM_NS;
        let alone = early.on_line >= AGREE.max(early.blocks.saturating_mul(ALONE));
        if (agreed || early.for_ns >= GIVE_IN_NS) && !alone {
            return Some(early.by_ns);
        }
        if early.for_ns >= STRAY_NS {
            self.early = None;
        }
        None
    }

    /// A block `off_ns` after the line, which has it at `due_ns`: how far the line steps, if it does.
    fn doubt(&mut self, due_ns: i64, off_ns: i64) -> Option<i64> {
        let new = Row {
            since_ns: due_ns,
            by_ns: off_ns,
            blocks: 0,
            same: true,
        };
        let mut off = self.off.unwrap_or(Off {
            since_ns: due_ns,
            by_ns: off_ns,
            agree: 0,
            blocks: 0,
            calm: self.calm_ns >= CALM_NS,
            row: new,
        });
        off.blocks += 1;
        if off_ns < off.by_ns.saturating_sub(DOUBT_NS) {
            off.agree = 1;
        } else if off_ns <= off.by_ns.saturating_add(DOUBT_NS) {
            off.agree = off.agree.saturating_add(1);
        }
        off.by_ns = off.by_ns.min(off_ns);
        // The block that was being taken when the card lost frames may be less late than those
        // after the loss: they are judged by themselves too.
        if off_ns.abs_diff(off.row.by_ns) > DOUBT_NS.unsigned_abs() {
            off.row = new;
        }
        off.row.same &= off_ns.abs_diff(off.row.by_ns) <= SAME_NS;
        off.row.by_ns = off.row.by_ns.min(off_ns);
        off.row.blocks = off.row.blocks.saturating_add(1);
        let (for_ns, row_ns) = (
            due_ns.saturating_sub(off.since_ns),
            due_ns.saturating_sub(off.row.since_ns),
        );
        if (off.agree >= AGREE && for_ns >= CONFIRM_NS) || for_ns >= GIVE_IN_NS {
            return Some(off.by_ns);
        }
        let soon = !self.never_soon
            && off.calm
            && off.row.same
            && off.row.by_ns > LARGE_NS
            && row_ns >= SAME_FOR_NS;
        if soon {
            self.soon = Some((off.row.by_ns, 0));
        }
        if soon || (off.row.blocks >= AGREE && row_ns >= CONFIRM_NS) {
            return Some(off.row.by_ns);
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

    /// A stamp before the line that is wrong (the card said that too much waits) moves
    /// nothing, and a real step forward meanwhile is followed as ever.
    #[test]
    fn a_stray_before_the_line_is_not_followed() {
        let mut card = Card::new(48_000, 0.0, &[480]);
        (0..100).for_each(|_| assert_eq!(card.stamp(0), 0));
        assert_eq!(card.stamp(-9 * MS), 0);
        (0..200).for_each(|_| assert_eq!(card.stamp(0), 0));
        assert_eq!(card.line.counts.steps, 0);
        card.stamp(-9 * MS);
        (0..60).for_each(|_| assert_eq!(card.stamp(0), 0));
        card.now_ns += 22e6;
        (0..3).for_each(|_| assert_eq!(card.stamp(0), -22 * MS));
        assert_eq!(card.stamp(0), 0);
        assert_eq!(card.line.counts.steps, 1);
    }

    /// A thread held off again and again so that two or three blocks in a row are late by the
    /// same time: that is taken for a loss once, and taken back; not again for this input. A
    /// real loss is followed after it too, at the fourth block.
    #[test]
    fn blocks_late_alike_make_one_false_step_and_no_more() {
        for (blocks, block) in [(2, 480), (3, 480), (2, 960)] {
            let mut card = Card::new(48_000, 20.0, &[block]);
            let mut worst = 0;
            for time in 0..10 {
                (0..100).for_each(|_| {
                    card.stamp(0);
                });
                for _ in 0..blocks {
                    let off = card.stamp(12 * MS);
                    if time > 0 {
                        worst = worst.max(off.abs());
                    }
                }
            }
            (0..100).for_each(|_| {
                card.stamp(0);
            });
            let what = format!("{blocks} of {block}: {:?}", card.line.counts);
            assert_eq!(card.line.counts.steps, 2, "there and back, {what}");
            assert!(worst < MS, "{worst} ns, {what}");
            card.now_ns += 22e6;
            (0..3).for_each(|_| assert!(card.stamp(0) < -20 * MS, "{what}"));
            assert!(card.stamp(0).abs() <= 1_000, "{what}");
        }
    }

    /// How a card loses frames: the thread is held off, so a stamp is late, and while it is, the
    /// buffer runs over, by about as much or by more. That stamp does not hold up the others.
    #[test]
    fn a_loss_after_a_late_stamp_is_followed_in_time() {
        for (late_ms, lost_ms) in [
            (60, 62),
            (60, 60),
            (20, 62),
            (12, 22),
            (3, 5),
            (9, 3),
            (40, 22),
        ] {
            for (block, within_ms) in [(64, 45), (480, 45), (1_024, 90)] {
                let mut card = Card::new(48_000, 0.0, &[block]);
                while card.now_ns < 6e9 {
                    assert_eq!(card.stamp(0), 0);
                }
                card.stamp(late_ms * MS);
                card.now_ns += (lost_ms * MS) as f64;
                let begun = card.now_ns;
                while card.stamp(0).abs() > 1_000 {
                    let took = card.now_ns - begun - f64::from(block) / 48e-6;
                    let what = format!("{late_ms} ms late, {lost_ms} ms lost, {block}: {took} ns");
                    assert!(took <= (within_ms * MS) as f64, "{what}");
                }
                assert_eq!(card.line.counts.steps, 1);
            }
        }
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
