// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! What a mixer remembers of its card, so that a feed added to a card that
//! already runs need not listen to it first.
//!
//! A feed's delay is the most its card asked for over 200 ms
//! ([`LinkOffset::SETTLES_MS`]) and the network's allowance. The card is the
//! same for every feed, and asks whether any plays or not: [`CardMemory`]
//! keeps the last 200 ms of what it asked, and a new feed is told them as
//! if it had been there ([`LinkOffset::card_was`]). It then plays at the
//! delay it would have learned by listening.
//!
//! Only while the card is what it was. What went before is forgotten, and a
//! new feed listens for what is missing of 200 ms, as it always has:
//!
//! - when the card has just been opened (each output has a mixer of its own,
//!   which knows nothing yet; so has a card at another rate);
//! - when a block's time is more than [`SAME_NS`] from where the block before
//!   ended: an underrun, a card held up or opened again underneath;
//! - when the machine slept, which the local clock does not count;
//! - when a block is longer or shorter than the one before by more than
//!   [`SAME_NS`]: another buffer size;
//! - when the card asks for more than [`SAME_NS`] more than in all of the
//!   200 ms;
//! - when for [`LESS_NS`], three blocks at least, it has asked for more than
//!   [`SAME_NS`] less than it did for as long before: then only what is older
//!   goes. An odd block or two are no such delay, and count for 200 ms, as
//!   for a feed that listens.
//!
//! A stream timed by its own packets that began less than 200 ms ago, or
//! again after a silence, is not told either: its clock still moves to the
//! earliest of them, which the wait has always kept from being heard. The clock
//! says when it began.
//!
//! A step of PTP's time is not among them: what a card asks for is counted on
//! the local clock.

use std::collections::VecDeque;

use anyway_stream::playout::LinkOffset;

/// Two figures of a card less far apart than this are the same card's. Half
/// of what a feed timed by PTP is allowed for the network (10 ms), so that a
/// delay short by all of it is still covered, and never raised for it.
const SAME_NS: i64 = 5_000_000;
/// How long a card asks for less before its earlier most is no longer its.
const LESS_NS: i64 = 50_000_000;
const LESS_BLOCKS: u32 = 3;
/// Blocks shorter than this are remembered together, by the one that asked
/// for the most: the memory has a fixed size, and telling a feed a fixed cost.
const TOGETHER_NS: i64 = 4_000_000;
/// Room for [`LinkOffset::SETTLES_MS`] of blocks put together, and to spare.
const ROOM: usize = 64;

/// Some blocks the card asked for, one after the other.
#[derive(Debug, Clone, Copy)]
struct Asked {
    /// Device frames of all of them.
    frames: usize,
    /// How far ahead of the converter the one that needed the most was asked
    /// for, and its device frames.
    ahead_ns: i64,
    block: usize,
}

/// See the module's description. Asks for no memory once made.
#[derive(Debug)]
pub(crate) struct CardMemory {
    rate: u32,
    asked: VecDeque<Asked>,
    /// Device frames of all of `asked`.
    frames: usize,
    /// When the block after the last one should reach the converter, and
    /// the last one's length.
    last: Option<(i64, usize)>,
    /// Blocks in a row that needed clearly less than the most, and how long
    /// they were.
    less_blocks: u32,
    less_ns: i64,
    /// The machine's sleeps, as last counted.
    sleeps: u64,
    /// For tests: feeds learn the card, and count what is received, as they
    /// did before there was a memory.
    #[cfg(test)]
    pub as_before: bool,
}

/// What a card needs for a block, in stream frames, and the block's length:
/// its delay to playing it, the block, and the resampler's `reach` ahead.
pub(crate) fn card_need(
    ahead_ns: i64,
    frames: usize,
    stream_rate: u32,
    device_rate: u32,
    reach: u32,
) -> (u32, u32) {
    let ratio = stream_rate as f64 / device_rate as f64;
    let block = (frames as f64 * ratio).ceil() as u32;
    let delay = (ahead_ns as f64 * stream_rate as f64 / 1e9).ceil() as u32;
    (delay.saturating_add(block).saturating_add(reach), block)
}

impl CardMemory {
    pub fn new(rate: u32) -> CardMemory {
        CardMemory {
            rate,
            asked: VecDeque::with_capacity(ROOM),
            frames: 0,
            last: None,
            less_blocks: 0,
            less_ns: 0,
            sleeps: 0,
            #[cfg(test)]
            as_before: false,
        }
    }

    /// Whether feeds start without it, for tests that compare.
    pub fn as_before(&self) -> bool {
        #[cfg(test)]
        return self.as_before;
        #[cfg(not(test))]
        false
    }

    fn ns(&self, frames: usize) -> i64 {
        (frames as i128 * 1_000_000_000 / i128::from(self.rate.max(1))) as i64
    }

    fn need_ns(&self, ahead_ns: i64, block: usize) -> i64 {
        ahead_ns.saturating_add(self.ns(block))
    }

    fn forget(&mut self) {
        self.asked.clear();
        self.frames = 0;
        (self.less_blocks, self.less_ns) = (0, 0);
    }

    fn drop_oldest(&mut self) {
        if let Some(oldest) = self.asked.pop_front() {
            self.frames -= oldest.frames;
        }
    }

    /// Before a block is played: forgets what is no longer so by what the
    /// card asks now, and what is not needed any more. `sleeps` is how often
    /// the machine has slept.
    pub fn before_block(&mut self, play_local_ns: i64, ahead_ns: i64, frames: usize, sleeps: u64) {
        let same_time = self.last.is_some_and(|(expected, before)| {
            play_local_ns.saturating_sub(expected).saturating_abs() <= SAME_NS
                && (self.ns(frames) - self.ns(before)).abs() <= SAME_NS
        });
        let slept = std::mem::replace(&mut self.sleeps, sleeps) != sleeps;
        if slept || !same_time {
            self.forget();
        }
        let need = self.need_ns(ahead_ns, frames);
        let needs = |asked: &Asked| self.need_ns(asked.ahead_ns, asked.block);
        let most = self.asked.iter().map(needs).max();
        if let Some(most) = most {
            if need.saturating_sub(most) > SAME_NS {
                self.forget();
            } else if most.saturating_sub(need) > SAME_NS {
                self.less_blocks += 1;
                self.less_ns = self.less_ns.saturating_add(self.ns(frames));
                let near = |asked: &&Asked| {
                    most.saturating_sub(self.need_ns(asked.ahead_ns, asked.block)) <= SAME_NS
                };
                let long = |frames: usize| self.ns(frames) >= LESS_NS;
                if self.less_blocks >= LESS_BLOCKS
                    && self.less_ns >= LESS_NS
                    && long(self.asked.iter().filter(near).map(|a| a.frames).sum())
                {
                    let last = self.asked.iter().rposition(|asked| near(&asked));
                    (0..=last.unwrap_or(0)).for_each(|_| self.drop_oldest());
                    (self.less_blocks, self.less_ns) = (0, 0);
                }
            } else {
                (self.less_blocks, self.less_ns) = (0, 0);
            }
        }
        // As much as makes 200 ms with this block, and no more.
        let window = self.rate as usize * LinkOffset::SETTLES_MS as usize / 1000;
        while let Some(oldest) = self.asked.front() {
            if self.frames - oldest.frames + frames < window {
                break;
            }
            self.drop_oldest();
        }
    }

    /// After it: remembers the block.
    pub fn after_block(&mut self, play_local_ns: i64, ahead_ns: i64, frames: usize) {
        let next = play_local_ns.saturating_add(self.ns(frames));
        self.last = Some((next, frames));
        if frames == 0 {
            return;
        }
        self.frames += frames;
        let need = self.need_ns(ahead_ns, frames);
        let (rate, together) = (i64::from(self.rate), TOGETHER_NS);
        if let Some(newest) = self.asked.back_mut() {
            let ns = |frames: usize| frames as i64 * 1_000_000_000 / rate.max(1);
            if ns(newest.frames) < together {
                newest.frames += frames;
                if need > newest.ahead_ns.saturating_add(ns(newest.block)) {
                    (newest.ahead_ns, newest.block) = (ahead_ns, frames);
                }
                return;
            }
        }
        if self.asked.len() == ROOM {
            self.drop_oldest();
        }
        self.asked.push_back(Asked {
            frames,
            ahead_ns,
            block: frames,
        });
    }

    /// Tells a feed's offset, new, what the card asked for before the feed's
    /// first block. `reach` is its resampler's, ahead.
    pub fn tell(&self, offset: &mut LinkOffset, stream_rate: u32, reach: u32) {
        for asked in &self.asked {
            let (need, _) = card_need(asked.ahead_ns, asked.block, stream_rate, self.rate, reach);
            let (_, length) = card_need(0, asked.frames, stream_rate, self.rate, 0);
            offset.card_was(need, length);
        }
    }

    /// For how long it knows the card, in ms, up to now.
    #[cfg(test)]
    pub fn known_ms(&self) -> f64 {
        self.frames as f64 * 1e3 / f64::from(self.rate)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyway_stream::playout::OffsetStep;

    const RATE: u32 = 48_000;
    const MS: i64 = 1_000_000;

    /// A card of blocks of `frames`, at time `at`.
    struct Card {
        memory: CardMemory,
        at: i64,
        sleeps: u64,
    }

    impl Card {
        fn new() -> Card {
            Card {
                memory: CardMemory::new(RATE),
                at: 5_000 * MS,
                sleeps: 0,
            }
        }

        /// Blocks asked for `ahead_ms` ahead; what is known in the last.
        fn run(&mut self, blocks: usize, frames: usize, ahead_ms: f64) -> f64 {
            let ahead = (ahead_ms * 1e6) as i64;
            let mut known = 0.0;
            for _ in 0..blocks {
                let sleeps = self.sleeps;
                self.memory.before_block(self.at, ahead, frames, sleeps);
                known = self.memory.known_ms();
                self.memory.after_block(self.at, ahead, frames);
                self.at += self.memory.ns(frames);
            }
            known
        }

        fn need_ms(&self) -> f64 {
            let memory = &self.memory;
            let needs = |a: &Asked| memory.need_ns(a.ahead_ns, a.block);
            memory.asked.iter().map(needs).max().unwrap_or(0) as f64 / 1e6
        }
    }

    #[test]
    fn a_card_just_opened_is_known_for_as_long_as_it_ran() {
        let mut card = Card::new();
        assert_eq!(card.run(1, 480, 5.0), 0.0);
        assert_eq!(card.run(9, 480, 5.0), 90.0);
        // With the block that is asked for now: 200 ms.
        assert_eq!(card.run(500, 480, 5.0), 190.0);
        for frames in [1, 7, 32, 64, 128, 256, 512, 1_024, 4_096, 12_000] {
            let mut card = Card::new();
            let known = card.run(96_000 / frames, frames, 5.0) + frames as f64 / 48.0;
            assert!((200.0..=290.0).contains(&known), "{frames}: {known}");
            assert!(card.memory.asked.len() < ROOM, "{frames}");
        }
    }

    #[test]
    fn it_forgets_a_card_that_is_no_longer_the_same() {
        let settled = || {
            let mut card = Card::new();
            assert_eq!(card.run(100, 480, 5.0), 190.0);
            card
        };
        // Its own small jitter is the card's.
        let mut card = settled();
        card.at += 2 * MS;
        assert_eq!(card.run(1, 480, 8.0), 190.0);
        // An underrun, a card held up, a clock that went back.
        for jump in [6, 40, 3_600_000, -6, -3_600_000] {
            let mut card = settled();
            card.at += jump * MS;
            assert_eq!(card.run(1, 480, 5.0), 0.0, "{jump} ms");
            assert_eq!(card.run(5, 480, 5.0), 50.0);
        }
        // A sleep the local clock did not count.
        let mut card = settled();
        card.sleeps += 1;
        assert_eq!(card.run(1, 480, 5.0), 0.0);
        // Another buffer size, up or down.
        assert_eq!(settled().run(1, 1_024, 5.0), 0.0);
        assert_eq!(settled().run(1, 128, 5.0), 0.0);
        assert!(settled().run(1, 441, 5.0) >= 190.0);
        // A delay that has grown.
        assert_eq!(settled().run(1, 480, 10.1), 0.0);
        assert_eq!(settled().run(1, 480, 9.9), 190.0);
    }

    #[test]
    fn a_delay_that_came_down_goes_after_50_ms_and_an_odd_block_after_200() {
        let mut card = Card::new();
        card.run(100, 480, 25.0);
        assert_eq!(card.run(4, 480, 5.0), 190.0);
        assert_eq!(card.need_ms(), 35.0);
        assert_eq!(card.run(1, 480, 5.0), 40.0);
        assert_eq!(card.need_ms(), 15.0);
        // One odd block among good ones: listened to anew, with it.
        let mut card = Card::new();
        card.run(100, 480, 5.0);
        assert_eq!(card.run(1, 480, 30.0), 0.0);
        assert_eq!(card.run(19, 480, 5.0), 190.0);
        assert_eq!(card.need_ms(), 40.0);
        assert_eq!(card.run(1, 480, 5.0), 190.0);
        assert_eq!(card.need_ms(), 15.0);
        // A card whose most comes now and then keeps it.
        let mut card = Card::new();
        for _ in 0..100 {
            card.run(1, 480, 14.0);
            card.run(9, 480, 5.0);
        }
        assert_eq!((card.memory.known_ms(), card.need_ms()), (200.0, 24.0));
    }

    /// Told what the card asked for, an offset is what one becomes that
    /// listened: at every rate and block, on a card that jitters.
    #[test]
    fn a_feed_that_is_told_plays_at_the_delay_of_one_that_listened() {
        for rate in [44_100u32, 48_000, 96_000, 192_000] {
            for stream in [44_100u32, 48_000, 96_000] {
                for frames in [32usize, 64, 480, 512, 1_024, 4_096] {
                    let mut memory = CardMemory::new(rate);
                    let mut listens = LinkOffset::automatic(stream, stream / 100);
                    let mut at = 0;
                    let mut random = 7u64;
                    loop {
                        random = random.wrapping_mul(6_364_136_223_846_793_005) + 1;
                        let ahead = 9 * MS + (random >> 40) as i64 % (2 * MS);
                        memory.before_block(at, ahead, frames, 0);
                        let (card, block) = card_need(ahead, frames, stream, rate, 48);
                        let mut told = LinkOffset::automatic(stream, stream / 100);
                        memory.tell(&mut told, stream, 48);
                        let step = listens.before_block(card, block);
                        let told_step = told.before_block(card, block);
                        if step != OffsetStep::Settling {
                            // A listener counts every block up to a whole
                            // frame of its stream, and so may be done sooner.
                            assert!(told_step == step || rate != stream);
                            if told_step == step {
                                let apart = i64::from(told.frames()) - i64::from(listens.frames());
                                assert!(apart.abs() <= 1, "{rate} {stream} {frames}: {apart}");
                            }
                            break;
                        }
                        assert_eq!(told_step, step);
                        memory.after_block(at, ahead, frames);
                        at += memory.ns(frames);
                    }
                }
            }
        }
    }
}
