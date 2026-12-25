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
//! to [`SAME_NS`], after a time of [`CALM_NS`] with none off (a thread is not
//! held off twice for the same time); and after [`GIVE_IN_NS`] in any case.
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
const LARGE_NS: i64 = i64::MAX;
/// this close to each other,
const SAME_NS: u64 = 100_000;
/// over this long at least,
const SAME_FOR_NS: i64 = 8_000_000;
/// with none off the line for this long before them, are a step.
const CALM_NS: i64 = 500_000_000;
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
        let soon = off.calm && off.row.same && off.row.by_ns > LARGE_NS && row_ns >= SAME_FOR_NS;
        if soon || (off.row.blocks >= AGREE && row_ns >= CONFIRM_NS) {
            return Some(off.row.by_ns);
        }
        self.off = Some(off);
        None
    }
}
