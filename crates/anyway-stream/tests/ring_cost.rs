// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! What one packet costs the receive ring, written and read, measured
//! rather than assumed. Ignored: it measures, it does not check, and only
//! a release build means anything. Run it alone:
//!
//! ```text
//! cargo test --release -p anyway-stream --test ring_cost -- --ignored --nocapture
//! ```
//!
//! It prints, for each format, the time of one packet's put in order, of
//! one put a ring's length ahead of the last (a one-frame packet), and of
//! reading one packet's frames, each the median of several runs; for 64
//! channels also with one of them kept.

use std::hint::black_box;
use std::time::Instant;

use anyway_stream::ring::{ring_of, ChannelSet};

/// Frames a receive session's ring holds at 48 kHz (doubled at 96 kHz).
const CAPACITY_48K: usize = 65_536;
const PACKETS: u32 = 100_000;
const RUNS: usize = 7;

fn median(mut samples: Vec<f64>) -> f64 {
    samples.sort_by(f64::total_cmp);
    samples[samples.len() / 2]
}

/// Nanoseconds a packet with the first `used` channels kept: in order, far
/// ahead, and read.
fn measure(channels: usize, used: u16, rate: u32) -> (f64, f64, f64) {
    let frames = (rate / 1000) as usize;
    let capacity = CAPACITY_48K * (rate as usize / 48_000);
    let samples: Vec<f32> = (0..frames * channels).map(|i| i as f32 * 1e-4).collect();
    let one: Vec<f32> = vec![0.25; channels];
    let mut out = vec![0.0f32; frames * channels];
    let (mut in_order, mut ahead, mut read) = (Vec::new(), Vec::new(), Vec::new());
    for _ in 0..RUNS {
        let (mut writer, mut reader) =
            ring_of(channels, capacity, ChannelSet::of(0..used)).expect("room for it");
        let held = writer.capacity_frames() as u32;
        let mut position = 0u32;
        let began = Instant::now();
        for _ in 0..PACKETS {
            writer.put(position, black_box(&samples));
            position = position.wrapping_add(frames as u32);
        }
        in_order.push(began.elapsed().as_nanos() as f64 / f64::from(PACKETS));

        let behind = held / 2;
        let began = Instant::now();
        for n in 0..PACKETS {
            let at = position
                .wrapping_sub(behind)
                .wrapping_add((n % 64) * frames as u32);
            reader.read(at, black_box(&mut out));
        }
        read.push(began.elapsed().as_nanos() as f64 / f64::from(PACKETS));

        // Fewer: before the change each of these cleared the whole ring.
        let jumps = 200u32;
        let began = Instant::now();
        for _ in 0..jumps {
            position = position.wrapping_add(held + 1);
            writer.put(position, black_box(&one));
        }
        ahead.push(began.elapsed().as_nanos() as f64 / f64::from(jumps));
    }
    (median(in_order), median(ahead), median(read))
}

#[test]
#[ignore = "measures; run alone in a release build"]
fn the_cost_of_one_packet_to_the_ring() {
    for (channels, used, rate) in [
        (8, 8, 96_000),
        (2, 2, 48_000),
        (64, 64, 48_000),
        (64, 1, 48_000),
    ] {
        let (in_order, ahead, read) = measure(channels, used, rate);
        println!(
            "{channels} ch, {used} kept, {} kHz, {} frames a packet: put in order {in_order:.0} ns, \
             one-frame put a ring ahead {ahead:.0} ns, read {read:.0} ns",
            rate / 1000,
            rate / 1000
        );
    }
}
