// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! A playout that has fallen behind by about all its ring holds: no block
//! takes long, and the sound is back as soon as there is any. The time here is counted, not waited for.

use std::time::{Duration, Instant};

use anyway_stream::playout::Playout;
use anyway_stream::ring::{ring, RingReader, RingWriter};

const DEVICE: u32 = 48_000;
/// 10 ms of the device's.
const BLOCK: usize = 480;

/// What a receive session's ring holds at `rate`: 65,536 frames at 48 kHz, 131,072 at 96.
fn held(rate: u32) -> usize {
    (rate as usize * 4 / 3).next_power_of_two()
}

struct Rig {
    writer: RingWriter,
    reader: RingReader,
    playout: Playout,
    rate: u32,
    /// Ticks of 10 ms the sender has sent, and the time in ticks the next block plays.
    sent: u64,
    longest: Duration,
    silent_blocks: u64,
}

impl Rig {
    fn new(rate: u32) -> Rig {
        let (writer, reader) = ring(1, held(rate));
        Rig {
            writer,
            reader,
            playout: Playout::new(1, rate, DEVICE),
            rate,
            sent: 0,
            longest: Duration::ZERO,
            silent_blocks: 0,
        }
    }

    /// The stream frame that belongs to `tick`.
    fn frame(&self, tick: u64) -> u32 {
        (tick * u64::from(self.rate) / 100) as u32
    }

    /// The next 10 ms arrive.
    fn send(&mut self) {
        let (from, to) = (self.frame(self.sent), self.frame(self.sent + 1));
        let samples = vec![0.5; to.wrapping_sub(from) as usize];
        self.writer.put(from, &samples);
        self.sent += 1;
    }

    /// Plays the block of `tick`, 40 ms behind the stream; whether it sounds to its end.
    fn play(&mut self, tick: u64) -> bool {
        let target = self.frame(tick).wrapping_sub(self.rate / 25);
        let mut out = [0.0f32; BLOCK];
        let began = Instant::now();
        self.playout
            .render_timed(&mut self.reader, (target, 0.0), &mut out, 0);
        self.longest = self.longest.max(began.elapsed());
        let sounds = out[BLOCK - 48..].iter().all(|s| *s > 0.4);
        self.silent_blocks += u64::from(!sounds);
        sounds
    }
}

/// The machine stands still for `still` ticks while the stream goes on. Then the card plays what
/// is due now, or (`catches_up`) every block it missed, four in the time of one. The longest
/// block, and how many were silent after.
fn stands_still(rate: u32, still: u64, catches_up: bool) -> (Duration, u64) {
    let mut rig = Rig::new(rate);
    // The ring is full before the last blocks played.
    for _ in 0..180 {
        rig.send();
    }
    let mut next = rig.sent;
    for _ in 0..20 {
        rig.send();
        rig.play(next);
        next += 1;
    }
    (rig.silent_blocks, rig.longest) = (0, Duration::ZERO);
    for _ in 0..still {
        rig.send();
    }
    if !catches_up {
        next = rig.sent - 1;
    }
    for _ in 0..80 {
        rig.send();
        for _ in 0..4 {
            if next < rig.sent {
                rig.play(next);
                next += 1;
            }
        }
    }
    assert_eq!(next, rig.sent, "{rate} Hz: caught up");
    (rig.longest, rig.silent_blocks)
}

/// The same again, twice, where a block was slow: a machine that holds the test off is no slow
/// block.
fn surely(run: impl Fn() -> (Duration, u64)) -> (Duration, u64) {
    let (mut longest, silent) = run();
    for _ in 0..2 {
        if longest > SLOW {
            longest = longest.min(run().0);
        }
    }
    (longest, silent)
}

/// Far more than any block takes, in a debug build on a busy machine too.
const SLOW: Duration = Duration::from_millis(200);

#[test]
fn a_playout_behind_by_all_the_ring_holds_catches_up_at_once() {
    for rate in [44_100, 48_000, 96_000, 192_000] {
        for catches_up in [false, true] {
            let mut worst = (Duration::ZERO, 0, 0);
            for still in (130..=160).step_by(5) {
                let (longest, silent) = surely(|| stands_still(rate, still, catches_up));
                if longest > worst.0 {
                    worst = (longest, silent, still * 10);
                }
                assert!(
                    longest < SLOW,
                    "{rate} Hz, still for {still}0 ms, catching up {catches_up}: {longest:?}"
                );
                // What it plays now is there at once; what it missed is, but for what the ring
                // has let go of meanwhile.
                assert!(silent <= if catches_up { 60 } else { 1 }, "{silent}");
            }
            println!("measured: {rate} Hz, catching up {catches_up}: longest block {:?}, then {} blocks silent, still for {} ms", worst.0, worst.1, worst.2);
        }
    }
}
