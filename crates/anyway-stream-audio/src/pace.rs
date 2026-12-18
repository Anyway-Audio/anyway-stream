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
//! rate on the local clock, as a card would.
//!
//! A card is not mistaken for one. Over any window a card moves at most its rate times the
//! window, plus one buffer (a refill after an underrun, or its first fill, cannot exceed its
//! buffer). A window counts as fast only past [`UNCLOCKED_RATIO`] times the rate plus
//! [`BUFFER_NS`] of frames, and a device is paced only after [`FAST_WINDOWS`] fast windows
//! running. So a card whose buffer is up to [`BUFFER_NS`] long never has a fast window, and a
//! card with a longer one would need a refill in each of three windows running. Should a card be
//! paced even so, its callbacks then come when its converter needs them, at or after their time,
//! and after [`UNPACED_AFTER_NS`] of that it is let go.
//!
//! A device with no clock is found [`WINDOW_NS`] after its first callback plus
//! [`FAST_WINDOWS`] windows, two seconds, and resyncs only in that time. One that runs less than
//! three times its rate (1.5 times, plus the slack, over a half-second window) is not found;
//! the measured `null` device ran seven times its rate.

/// The time over which a device's rate is measured.
pub const WINDOW_NS: i64 = 500_000_000;

/// A window counts as fast when the device took or gave more than this times its sample rate
/// over the window, plus [`BUFFER_NS`] of frames. A card is within 0.1 % of its rate; a device
/// with no clock runs as fast as the machine does.
pub const UNCLOCKED_RATIO: f64 = 1.5;

/// One buffer of slack in each window: the longest buffer a card is taken to have. Two periods
/// of 16 384 frames at 44.1 kHz, the largest a raw ALSA device was seen to choose, are 0.74 s.
pub const BUFFER_NS: i64 = 750_000_000;

/// How many fast windows running find a device with no clock. A card's refill is one burst; a
/// device with no clock is fast in every window.
pub const FAST_WINDOWS: u8 = 3;

/// A paced device none of whose callbacks needed to wait more than half its block for this long
/// has a clock after all (its callbacks come when its converter needs them), and is let go.
pub const UNPACED_AFTER_NS: i64 = 2_000_000_000;

/// A paced device is retimed from now only when behind its time by more than this and more
/// than its block: less is caught up, so that a scheduler's jitter on small blocks loses no
/// time (each retime loses the lateness, and frequent ones would run the device slow).
pub const RETIME_NS: i64 = 20_000_000;

/// The longest one callback is made to wait. A block longer than this (a device asking for
/// seconds at once) is waited for over the callbacks after it: each of them waits this long,
/// one block per this time, until the device is back to its time.
pub const LONGEST_WAIT_NS: i64 = 100_000_000;

/// Which way the frames go: what a callback's frames must wait for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Direction {
    /// Frames given to the device: a block may start once the local clock has reached its first
    /// frame's time.
    Output,
    /// Frames taken from the device: a block may be taken once the local clock has reached the
    /// time of its last frame, when a converter would have made them all.
    Input,
}

/// A paced device: when it was paced from, and since when it has not needed to wait.
#[derive(Debug, Clone, Copy)]
struct Paced {
    /// The time the device is paced from: (local time, frames then).
    from: (i64, u64),
    /// Since when no callback has needed to wait more than half its block.
    unneeded_since: i64,
    /// When the last callback's block starts: its first frame's time.
    block_start_ns: i64,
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
    /// Fast windows running.
    fast: u8,
    /// Once found unclocked, how it is paced.
    paced: Option<Paced>,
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
            fast: 0,
            paced: None,
        }
    }

    /// Whether the device was found to have no clock, and is paced.
    pub fn paced(&self) -> bool {
        self.paced.is_some()
    }

    /// When the block of the last callback starts, in local time, if the device is paced: the
    /// time its first frame is due. For a paced input this is when its first frame was made,
    /// which the device itself cannot say.
    pub fn block_start_ns(&self) -> Option<i64> {
        self.paced.map(|paced| paced.block_start_ns)
    }

    /// Told of a callback of `frames` frames at local time `now_ns`: how long it should wait
    /// first, in nanoseconds (0: not at all, as for every card), at most [`LONGEST_WAIT_NS`].
    pub fn wait_ns(&mut self, now_ns: i64, frames: usize) -> i64 {
        let before = self.frames;
        self.frames = self.frames.saturating_add(frames as u64);
        if let Some(mut paced) = self.paced {
            let counted = match self.direction {
                Direction::Output => before,
                Direction::Input => self.frames,
            };
            let block_ns = self.frames_ns(frames as u64);
            let (from_ns, from_frames) = paced.from;
            let due = from_ns + self.frames_ns(counted.saturating_sub(from_frames));
            let mut wait = due - now_ns;
            if -wait > block_ns.max(RETIME_NS) {
                // More than a block behind, and more than RETIME_NS (the machine was busy, or
                // slept): timed from now on, with no burst of callbacks to catch up. Less is
                // caught up, so that ordinary jitter loses no time. Being late is no sign of a
                // clock.
                paced.from = (now_ns, counted);
                paced.unneeded_since = now_ns;
                wait = 0;
            }
            if 2 * wait > block_ns {
                paced.unneeded_since = now_ns;
            } else if now_ns - paced.unneeded_since >= UNPACED_AFTER_NS {
                // Its callbacks come when it needs them: it has a clock. Measured afresh.
                self.paced = None;
                self.fast = 0;
                self.window = Some((now_ns, before));
                return 0;
            }
            // The time the block waits for: its first frame's (output) or its last's (input).
            let due = paced.from.0 + self.frames_ns(counted.saturating_sub(paced.from.1));
            paced.block_start_ns = match self.direction {
                Direction::Output => due,
                Direction::Input => due - block_ns,
            };
            self.paced = Some(paced);
            return wait.clamp(0, LONGEST_WAIT_NS);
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
        let limit = self.rate * (elapsed as f64 * UNCLOCKED_RATIO + BUFFER_NS as f64) / 1e9;
        self.fast = if taken > limit {
            self.fast.saturating_add(1)
        } else {
            0
        };
        self.window = Some((now_ns, before));
        if self.fast >= FAST_WINDOWS {
            let counted = match self.direction {
                Direction::Output => before,
                Direction::Input => self.frames,
            };
            let block_ns = self.frames_ns(frames as u64);
            self.paced = Some(Paced {
                from: (now_ns, counted),
                unneeded_since: now_ns,
                block_start_ns: match self.direction {
                    Direction::Output => now_ns,
                    Direction::Input => now_ns - block_ns,
                },
            });
        }
        0
    }

    fn frames_ns(&self, frames: u64) -> i64 {
        (frames as f64 * 1e9 / self.rate) as i64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 48_000;
    /// 480 frames: 10 ms at 48 kHz.
    const BLOCK: usize = 480;
    const BLOCK_NS: i64 = 10_000_000;

    /// Runs callbacks of `block` frames, the callbacks coming every `interval_ns` of local time
    /// unless the pacer makes them wait; the local time at the end, and the pacer.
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

    /// A device at 48 kHz, driven callback by callback on a synthetic local clock. Each wait is
    /// checked against the bound and added up, and the longest run of fast windows is kept.
    struct Device {
        pacer: Pacer,
        now: i64,
        waited: i64,
        frames: u64,
        longest_run: u8,
    }

    impl Device {
        fn new(direction: Direction) -> Device {
            Device {
                pacer: Pacer::new(RATE, direction),
                now: 1_000_000_000_000,
                waited: 0,
                frames: 0,
                longest_run: 0,
            }
        }

        /// One callback of `frames`, its wait, then `gap_ns` until the next.
        fn callback(&mut self, frames: usize, gap_ns: i64) -> i64 {
            let wait = self.pacer.wait_ns(self.now, frames);
            assert!((0..=LONGEST_WAIT_NS).contains(&wait), "{wait}");
            self.longest_run = self.longest_run.max(self.pacer.fast);
            self.now += wait + gap_ns;
            self.waited += wait;
            self.frames += frames as u64;
            wait
        }

        /// A card at its rate for `seconds`: a block every 10 ms.
        fn card(&mut self, seconds: f64) {
            for _ in 0..(seconds * 100.0).round() as usize {
                self.callback(BLOCK, BLOCK_NS);
            }
        }

        /// `seconds` of buffer filled at once: blocks back to back, 20 µs apart.
        fn fill(&mut self, seconds: f64) {
            for _ in 0..(seconds * 100.0).round() as usize {
                self.callback(BLOCK, 20_000);
            }
        }

        /// A device `ratio` times as fast as its rate, in blocks of 48 frames (1 ms), for
        /// `seconds` of local time.
        fn fast(&mut self, ratio: f64, seconds: f64) {
            let gap = (1_000_000.0 / ratio) as i64;
            let end = self.now + (seconds * 1e9) as i64;
            while self.now < end {
                self.callback(48, gap);
            }
        }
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
    fn a_card_with_a_half_second_buffer_is_not_paced_by_its_refills() {
        // A 0.5 s buffer, filled at start, then an xrun every 3 s for a minute: half of them
        // after a stall in which the buffer drained, half an extra buffer at once with no stall
        // (a refill on top of a running stream). No window even counts as fast.
        for direction in [Direction::Output, Direction::Input] {
            let mut dev = Device::new(direction);
            dev.fill(0.5);
            for xrun in 0..20 {
                dev.card(2.5);
                if xrun % 2 == 0 {
                    dev.now += 500_000_000;
                }
                dev.fill(0.5);
            }
            dev.card(5.0);
            assert!(!dev.pacer.paced(), "{direction:?}");
            assert_eq!(dev.waited, 0, "{direction:?}");
            assert_eq!(dev.longest_run, 0, "{direction:?}");
        }
    }

    #[test]
    fn a_card_refilled_close_to_the_threshold_is_not_counted_fast() {
        // A stall of 0.95 s, the buffer refilled at once, 0.55 s of steady blocks, and again,
        // for a minute: a window holds the refill and half a second of blocks, 1.45 s of frames,
        // just under 1.5 times its 0.5 s plus one buffer of slack (1.5 s).
        let mut dev = Device::new(Direction::Output);
        dev.card(1.0);
        for _ in 0..40 {
            dev.now += 950_000_000;
            dev.fill(0.95);
            dev.card(0.55);
        }
        assert!(!dev.pacer.paced());
        assert_eq!(dev.waited, 0);
        assert_eq!(dev.longest_run, 0);
    }

    #[test]
    fn a_card_with_a_buffer_longer_than_the_slack_is_not_paced_by_one_refill() {
        // A 1.2 s buffer: its refill mid-stream makes one window fast, but not three running.
        let mut dev = Device::new(Direction::Output);
        dev.fill(1.2);
        dev.card(3.0);
        dev.now += 1_200_000_000;
        dev.fill(1.2);
        dev.card(10.0);
        assert!(!dev.pacer.paced());
        assert_eq!(dev.waited, 0);
        assert_eq!(dev.longest_run, 1);
    }

    #[test]
    fn a_device_just_under_the_threshold_is_not_paced() {
        // 2.9 times its rate in every window, for ten seconds: under 1.5 times plus the slack,
        // three times the rate over a half-second window.
        let mut dev = Device::new(Direction::Output);
        dev.fast(2.9, 10.0);
        assert!(!dev.pacer.paced());
        assert_eq!(dev.longest_run, 0);
    }

    #[test]
    fn a_device_just_over_the_threshold_is_paced_after_three_windows() {
        // 3.1 times its rate: the first window opens half a second after the first callback,
        // and three fast windows later, at two seconds, it is paced.
        let mut dev = Device::new(Direction::Output);
        let start = dev.now;
        while !dev.pacer.paced() {
            dev.callback(48, (1_000_000.0 / 3.1) as i64);
            assert!(dev.now - start < 3_000_000_000, "not found");
        }
        let took = dev.now - start;
        assert!((2_000_000_000..2_010_000_000).contains(&took), "{took}");
    }

    #[test]
    fn a_device_fast_in_two_windows_running_is_not_paced() {
        // A second at 3.1 times its rate (two fast windows), then half a second at its rate,
        // again and again for a minute.
        let mut dev = Device::new(Direction::Output);
        dev.fast(1.0, 0.5);
        for _ in 0..40 {
            dev.fast(3.1, 1.0);
            dev.fast(1.0, 0.5);
        }
        assert!(!dev.pacer.paced());
        assert_eq!(dev.longest_run, 2);
    }

    #[test]
    fn a_device_with_no_clock_is_paced_to_its_rate() {
        // The measured case: 512 frames every 1.38 ms at a nominal 48 kHz, 7.7 times too
        // fast. Thirty seconds of the device's frames.
        let block = 512;
        let callbacks = 48_000 * 30 / block;
        for direction in [Direction::Output, Direction::Input] {
            let start = 1_000_000_000_000;
            let (end, pacer) = run(direction, 48_000, block, 1_380_000, callbacks);
            assert!(pacer.paced(), "{direction:?}");
            // Found after four windows (2 s of local time, in which 15.5 s of frames went),
            // then paced: the rest take their time.
            let took = (end - start) as f64 / 1e9;
            let speed = 512.0 / 48_000.0 / 1.38e-3;
            let found = 4.0 * WINDOW_NS as f64 / 1e9;
            let expected = found + (30.0 - found * speed);
            assert!(
                (expected - 0.1..=expected + 0.1).contains(&took),
                "{direction:?}: {took} s, expected {expected} s"
            );
        }
    }

    #[test]
    fn a_paced_device_takes_its_rate_over_every_second() {
        let mut dev = Device::new(Direction::Output);
        dev.fast(7.0, 3.0);
        assert!(dev.pacer.paced());
        for second in 0..10 {
            let frames = dev.frames;
            dev.fast(7.0, 1.0);
            let took = dev.frames - frames;
            assert!(
                (48_000 - 2 * 48..=48_000 + 2 * 48).contains(&took),
                "second {second}: {took} frames"
            );
        }
        assert!(dev.pacer.paced());
    }

    #[test]
    fn a_paced_device_whose_callbacks_need_no_wait_is_a_card_and_is_let_go() {
        // Judged to have no clock (fast for three seconds), then its callbacks come at its rate,
        // each at or after its time: within UNPACED_AFTER_NS it is let go, and stays so.
        for direction in [Direction::Output, Direction::Input] {
            let mut dev = Device::new(direction);
            dev.fast(7.0, 3.0);
            assert!(dev.pacer.paced(), "{direction:?}");
            dev.card(UNPACED_AFTER_NS as f64 / 1e9 + 0.5);
            assert!(!dev.pacer.paced(), "{direction:?}");
            assert!(dev.pacer.block_start_ns().is_none(), "{direction:?}");
            let waited = dev.waited;
            dev.card(60.0);
            assert!(!dev.pacer.paced(), "{direction:?}");
            assert_eq!(dev.waited, waited, "{direction:?}");
        }
    }

    #[test]
    fn a_device_with_no_clock_is_never_let_go() {
        let mut dev = Device::new(Direction::Input);
        dev.fast(7.0, 3.0);
        for _ in 0..60 {
            dev.fast(7.0, 1.0);
            assert!(dev.pacer.paced());
        }
    }

    #[test]
    fn a_capture_block_waits_for_its_last_frame() {
        let mut pacer = Pacer::new(48_000, Direction::Input);
        let mut now = 3_000_000_000;
        while !pacer.paced() {
            now += pacer.wait_ns(now, 480) + 10_000;
        }
        // Then 480 frames (10 ms) taken at once must wait 10 ms for their last frame.
        let wait = pacer.wait_ns(now, 480);
        assert!((9_000_000..=10_100_000).contains(&wait), "{wait}");
    }

    #[test]
    fn a_paced_block_starts_when_its_first_frame_is_due() {
        // Output: the block waits for its first frame, so it starts when the wait ends. Input:
        // it waits for its last, so its first frame came a block before the wait ends.
        for (direction, before_end) in [(Direction::Output, 0), (Direction::Input, BLOCK_NS)] {
            let mut pacer = Pacer::new(RATE, direction);
            let mut now = 3_000_000_000;
            while !pacer.paced() {
                assert_eq!(pacer.block_start_ns(), None, "{direction:?}");
                now += pacer.wait_ns(now, BLOCK) + 10_000;
            }
            for _ in 0..100 {
                let wait = pacer.wait_ns(now, BLOCK);
                assert!(wait > 0, "{direction:?}");
                now += wait;
                let start = pacer.block_start_ns().expect("paced");
                assert!(
                    (start - (now - before_end)).abs() <= 1_000,
                    "{direction:?}: {start} against {}",
                    now - before_end
                );
                now += 10_000;
            }
        }
    }

    #[test]
    fn a_paced_device_a_little_behind_is_retimed_with_no_burst() {
        // Paced, then the machine stalls for 0.3 s: the next callback goes at once, timed from
        // now, and the one after waits its block, with no run of callbacks to catch up.
        let mut dev = Device::new(Direction::Output);
        dev.fast(7.0, 3.0);
        assert!(dev.pacer.paced());
        dev.now += 300_000_000;
        assert_eq!(dev.callback(BLOCK, 10_000), 0);
        let wait = dev.callback(BLOCK, 10_000);
        assert!((9_000_000..=10_100_000).contains(&wait), "{wait}");
    }

    #[test]
    fn a_paced_device_of_small_blocks_is_not_retimed_by_jitter() {
        // 64-frame blocks (1.3 ms), paced; every tenth callback comes 3 ms late, more than a
        // block but less than RETIME_NS. It catches up: no time is lost, and every second
        // still takes the rate.
        let mut dev = Device::new(Direction::Output);
        dev.fast(7.0, 3.0);
        assert!(dev.pacer.paced());
        for second in 0..10 {
            let frames = dev.frames;
            let end = dev.now + 1_000_000_000;
            let mut n = 0u64;
            while dev.now < end {
                n += 1;
                let late = if n.is_multiple_of(10) { 3_000_000 } else { 0 };
                dev.callback(64, 10_000 + late);
            }
            let took = dev.frames - frames;
            assert!(
                (48_000 - 2 * 64..=48_000 + 2 * 64).contains(&took),
                "second {second}: {took} frames"
            );
        }
        assert!(dev.pacer.paced());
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
        for _ in 0..50 {
            assert_eq!(pacer.wait_ns(now, 480), LONGEST_WAIT_NS);
            now += LONGEST_WAIT_NS;
        }
    }
}
