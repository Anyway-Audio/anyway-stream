// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Pacing for a device that has no clock of its own.
//!
//! A sound card takes and gives frames at its sample rate, to within a few hundred parts per
//! million: its callbacks come as its converter needs them. Some devices have no converter.
//! ALSA's `null` device is one: it discards what it is given and captures silence, and its
//! callbacks come as fast as the machine runs them. Measured on Linux, a `null` output took
//! 341 000 frames a second at a nominal 48 kHz, seven times real time.
//!
//! A playout steers its read position towards a target taken from the local clock, at most
//! 1000 ppm faster or slower. A device seven times too fast puts the read position ahead of
//! the target by more than that every few blocks, and the playout jumps back each time: a
//! resync every three blocks, hundreds a second, while every packet arrives. A capture from
//! such a device writes frames faster than they are sent, and each block is a jump too.
//!
//! [`Pacer`] finds such a device by the rate it runs at, and from then on makes each callback
//! wait until the local clock has reached its block's time, so the device runs at its sample
//! rate on the local clock, as a card would. A card is never paced: it runs within
//! [`UNCLOCKED_RATIO`] of its rate over every [`WINDOW_NS`], measured from a window after its
//! first callback (its first callbacks fill its buffer at once, however long). A device with
//! no clock is found within two windows, a second at most, and resyncs only in that time.

/// The time over which a device's rate is measured.
pub const WINDOW_NS: i64 = 500_000_000;

/// A device that takes or gives frames faster than this times its sample rate, over
/// [`WINDOW_NS`], has no clock of its own. A card is within 0.1 % of its rate; a device with no
/// clock runs as fast as the machine does.
pub const UNCLOCKED_RATIO: f64 = 1.5;

/// The longest a callback is made to wait. A paced device is waited for in steps of at most this:
/// the wait is never longer than a block of a card would be.
pub const LONGEST_WAIT_NS: i64 = 100_000_000;

/// A paced device behind its time by more than this (the machine was busy, or slept) is timed
/// from now on, with no burst of callbacks to catch up.
const BEHIND_NS: i64 = 1_000_000_000;

/// Which way the frames go: what a callback's frames must wait for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// Frames given to the device: a block may start once the local clock has reached its first
    /// frame's time.
    Output,
    /// Frames taken from the device: a block may be taken once the local clock has reached the
    /// time of its last frame, when a converter would have made them all.
    Input,
}

/// Finds a device with no clock and paces its callbacks to the local clock. Kept by the
/// device's callback: no lock, no memory asked for.
#[derive(Debug, Clone)]
pub struct Pacer {
    rate: f64,
    direction: Direction,
    /// Frames the device has taken or given since it started.
    frames: u64,
    /// When the first callback came: the rate is measured only from a window later, so that
    /// a card's first callbacks, which fill its buffer at once, are not counted.
    first_ns: Option<i64>,
    /// Where the rate is being measured from: (local time, frames then).
    window: Option<(i64, u64)>,
    /// Once found unclocked, the time it is paced from: (local time, frames then).
    paced: Option<(i64, u64)>,
}

impl Pacer {
    /// A pacer for a device running at `rate` frames a second.
    pub fn new(rate: u32, direction: Direction) -> Pacer {
        Pacer {
            rate: f64::from(rate.max(1)),
            direction,
            frames: 0,
            first_ns: None,
            window: None,
            paced: None,
        }
    }

    /// Whether the device was found to have no clock, and is paced.
    pub fn paced(&self) -> bool {
        self.paced.is_some()
    }

    /// Told of a callback of `frames` frames at local time `now_ns`: how long it should wait
    /// first, in nanoseconds (0: not at all, as for every card), at most [`LONGEST_WAIT_NS`].
    pub fn wait_ns(&mut self, now_ns: i64, frames: usize) -> i64 {
        let before = self.frames;
        self.frames = self.frames.saturating_add(frames as u64);
        let counted = match self.direction {
            Direction::Output => before,
            Direction::Input => self.frames,
        };
        if let Some((from_ns, from_frames)) = self.paced {
            let due = from_ns + self.frames_ns(counted.saturating_sub(from_frames));
            if now_ns - due > BEHIND_NS {
                self.paced = Some((now_ns, counted));
                return 0;
            }
            return (due - now_ns).clamp(0, LONGEST_WAIT_NS);
        }
        let first_ns = *self.first_ns.get_or_insert(now_ns);
        let Some((from_ns, from_frames)) = self.window else {
            if now_ns - first_ns >= WINDOW_NS {
                self.window = Some((now_ns, before));
            }
            return 0;
        };
        let elapsed = now_ns - from_ns;
        if elapsed < WINDOW_NS {
            return 0;
        }
        let taken = before.saturating_sub(from_frames) as f64;
        if taken > self.rate * elapsed as f64 / 1e9 * UNCLOCKED_RATIO {
            self.paced = Some((now_ns, counted));
        }
        self.window = Some((now_ns, before));
        0
    }

    fn frames_ns(&self, frames: u64) -> i64 {
        (frames as f64 * 1e9 / self.rate) as i64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs callbacks of `block` frames for `seconds` of the device's own count, the callbacks
    /// coming every `interval_ns` of local time unless the pacer makes them wait; the local time
    /// at the end, and the pacer.
    fn run(
        direction: Direction,
        rate: u32,
        block: usize,
        interval_ns: i64,
        callbacks: usize,
    ) -> (i64, Pacer) {
        let mut pacer = Pacer::new(rate, direction);
        let mut now = 1_000_000_000_000;
        for _ in 0..callbacks {
            let wait = pacer.wait_ns(now, block);
            assert!((0..=LONGEST_WAIT_NS).contains(&wait), "{wait}");
            now += wait + interval_ns;
        }
        (now, pacer)
    }

    #[test]
    fn a_card_is_never_paced() {
        // 48 kHz in blocks of 480, every 10 ms, 200 ppm fast or slow, for an hour.
        for ppm in [-200.0, 0.0, 200.0] {
            let interval = (10_000_000.0 * (1.0 - ppm / 1e6)) as i64;
            let (_, pacer) = run(Direction::Output, 48_000, 480, interval, 360_000);
            assert!(!pacer.paced(), "{ppm} ppm");
            let (_, pacer) = run(Direction::Input, 48_000, 480, interval, 360_000);
            assert!(!pacer.paced(), "{ppm} ppm");
        }
    }

    #[test]
    fn a_card_whose_callbacks_come_in_bursts_is_not_paced() {
        // Four callbacks at once, then a pause of four blocks: the right rate over each window.
        let mut pacer = Pacer::new(48_000, Direction::Output);
        let mut now = 5_000_000_000;
        for i in 0..20_000 {
            assert_eq!(pacer.wait_ns(now, 512), 0);
            if i % 4 == 3 {
                now += 4 * 512 * 1_000_000_000 / 48_000;
            }
        }
        assert!(!pacer.paced());
    }

    #[test]
    fn a_card_that_fills_a_long_buffer_at_once_is_not_paced() {
        // A second of buffer asked for at once (100 callbacks of 480 back to back), then one
        // callback every 10 ms.
        let mut pacer = Pacer::new(48_000, Direction::Output);
        let mut now = 7_000_000_000;
        for _ in 0..100 {
            assert_eq!(pacer.wait_ns(now, 480), 0);
            now += 20_000;
        }
        for _ in 0..60_000 {
            assert_eq!(pacer.wait_ns(now, 480), 0);
            now += 10_000_000;
        }
        assert!(!pacer.paced());
    }

    #[test]
    fn a_device_with_no_clock_is_paced_to_its_rate() {
        // The measured case: 512 frames every 1.38 ms at a nominal 48 kHz, seven times too
        // fast. Ten seconds of the device's frames.
        let block = 512;
        let callbacks = 48_000 * 10 / block;
        for direction in [Direction::Output, Direction::Input] {
            let start = 1_000_000_000_000;
            let (end, pacer) = run(direction, 48_000, block, 1_380_000, callbacks);
            assert!(pacer.paced(), "{direction:?}");
            // Found after two windows (1 s of local time, in which 7.7 s of frames went), then
            // paced: the rest take their time.
            let took = (end - start) as f64 / 1e9;
            let unpaced = 2.0 * WINDOW_NS as f64 / 1_380_000.0 * 512.0 / 48_000.0;
            assert!(
                (10.0 - unpaced - 0.1..=10.1).contains(&took),
                "{direction:?}: {took} s"
            );
        }
    }

    #[test]
    fn paced_frames_go_no_sooner_than_their_time() {
        let mut pacer = Pacer::new(48_000, Direction::Output);
        let mut now = 2_000_000_000;
        let mut given = 0u64;
        let mut paced_from = None;
        for _ in 0..20_000 {
            let wait = pacer.wait_ns(now, 480);
            now += wait;
            if pacer.paced() {
                let (from_ns, from_frames) = *paced_from.get_or_insert((now, given));
                // Each block starts no sooner than its first frame's time (a nanosecond of
                // rounding aside).
                let due = from_ns + ((given - from_frames) as f64 * 1e9 / 48_000.0) as i64;
                assert!(now >= due - 1, "{now} < {due}");
            }
            given += 480;
            now += 100_000; // the machine runs a callback in 0.1 ms
        }
        assert!(pacer.paced());
    }

    #[test]
    fn a_capture_block_waits_for_its_last_frame() {
        let mut pacer = Pacer::new(48_000, Direction::Input);
        let mut now = 3_000_000_000;
        // Unclocked: found within a window.
        while !pacer.paced() {
            now += pacer.wait_ns(now, 480) + 10_000;
        }
        // Then 480 frames (10 ms) taken at once must wait 10 ms for their last frame.
        let wait = pacer.wait_ns(now, 480);
        assert!((9_000_000..=10_100_000).contains(&wait), "{wait}");
    }

    #[test]
    fn a_paced_device_far_behind_is_timed_from_now_with_no_burst() {
        let mut pacer = Pacer::new(48_000, Direction::Output);
        let mut now = 4_000_000_000;
        while !pacer.paced() {
            now += pacer.wait_ns(now, 480) + 10_000;
        }
        // The machine slept for 5 s: the next callbacks are not hurried to catch up, and then
        // wait for their time again.
        now += 5_000_000_000;
        assert_eq!(pacer.wait_ns(now, 480), 0);
        let wait = pacer.wait_ns(now, 480);
        assert!((9_000_000..=10_100_000).contains(&wait), "{wait}");
    }

    #[test]
    fn a_wait_is_never_longer_than_the_longest() {
        let mut pacer = Pacer::new(48_000, Direction::Output);
        let mut now = 6_000_000_000;
        while !pacer.paced() {
            now += pacer.wait_ns(now, 480) + 10_000;
        }
        // A huge block (10 s): the block after it waits at most the longest, again and again,
        // until its time.
        assert!(pacer.wait_ns(now, 480_000) <= 10_100_000);
        assert_eq!(pacer.wait_ns(now, 480), LONGEST_WAIT_NS);
    }
}
