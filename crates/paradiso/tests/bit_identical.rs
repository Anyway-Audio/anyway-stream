// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! What a playout plays, pinned bit for bit: a 48 kHz stream with lost
//! packets, a stall and steps of the target both ways, played at several
//! channel counts, device rates and block sizes, hashed. The hashes were
//! made with the code before playout counted what it played (commit
//! 1370410), so the counting is shown to change nothing that is played.
//!
//! Set `PARADISO_PRINT_HASHES` to print the hashes instead of checking
//! them. Linux only: the playout's arithmetic calls the platform's maths
//! library (`exp`, and `sin` for the resampler's kernel), whose last bit
//! may differ elsewhere.

#![cfg(target_os = "linux")]

use paradiso::playout::Playout;
use paradiso::proto::pcm::Encoding;
use paradiso::receiver::{Receiver, ReceiverConfig};
use paradiso::sender::Packetizer;

const RATE: u32 = 48_000;
const PACKET: u32 = 48;
const OFFSET: f64 = 1440.0;
const PHASE: f64 = 0.3;
const SECONDS: f64 = 2.5;
const FIRST: u32 = u32::MAX - 30_000;

/// (channels, device rate, block, hash of every sample played).
const PINNED: [(usize, u32, usize, u64); 7] = [
    (2, 48_000, 1, 0x00b3_67c4_d488_12e8),
    (2, 48_000, 32, 0xda74_2ce7_a71a_6271),
    (2, 44_100, 512, 0x2d9b_11cf_c721_0b7e),
    (8, 44_100, 4096, 0x6744_9653_5632_2325),
    (1, 96_000, 333, 0x6e21_b604_2aa8_5ccb),
    (64, 48_000, 512, 0x254a_07e1_cacb_1046),
    (2, 96_000, 64, 0x00b6_e01e_47b3_c175),
];

/// A value for each sample that is unlike its neighbours.
fn sample(frame: u32, channel: usize) -> f32 {
    let mixed = frame
        .wrapping_mul(2_654_435_761)
        .wrapping_add(channel as u32 * 40_503);
    (mixed >> 16) as f32 / 32_768.0 - 1.0
}

/// When the packet of stream frame `frame` (since `FIRST`) arrives, if
/// it does: on time, but for two holes and a stall.
fn arrival_s(frame: u32) -> Option<f64> {
    let ms = frame / PACKET;
    if (500..505).contains(&ms) || (900..930).contains(&ms) {
        return None;
    }
    if (1200..1260).contains(&ms) {
        return Some(1.3);
    }
    Some((frame + PACKET) as f64 / RATE as f64 + 0.001)
}

/// Where the target is moved from the steady one at `play_s`: 5 ms on,
/// 5 ms back, then 100 ms on.
fn step_frames(play_s: f64) -> f64 {
    match play_s {
        s if s >= 2.2 => 4800.0,
        s if s >= 1.9 => 0.0,
        s if s >= 1.6 => 240.0,
        _ => 0.0,
    }
}

fn hash_of(channels: usize, device_rate: u32, block: usize) -> (u64, u64) {
    let mut receiver = Receiver::new(ReceiverConfig {
        payload_type: 97,
        encoding: Encoding::L24,
        channels,
        sample_rate: RATE,
        capacity_frames: 24_000,
    });
    let mut reader = receiver.reader();
    let mut playout = Playout::new(channels, RATE, device_rate);
    let mut packets: Vec<(f64, u32)> = (0..(SECONDS * 1000.0) as u32 + 100)
        .filter_map(|index| {
            let frame = index * PACKET;
            arrival_s(frame).map(|at| (at, frame))
        })
        .collect();
    packets.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut audio = vec![0f32; PACKET as usize * channels];
    let mut bytes = Vec::new();
    let mut next = 0;
    let lead_s = block as f64 / device_rate as f64 + 0.001;
    let blocks = (SECONDS * device_rate as f64) as u64 / block as u64;
    let mut out = vec![0f32; block * channels];
    // FNV-1a, 64-bit.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for n in 0..blocks {
        let play_s = 0.25 + (n * block as u64) as f64 / device_rate as f64;
        while next < packets.len() && packets[next].0 <= play_s - lead_s {
            let frame = packets[next].1;
            for (index, slot) in audio.iter_mut().enumerate() {
                *slot = sample(frame + (index / channels) as u32, index % channels);
            }
            // The sequence number follows the timestamp, as a sender's
            // would, whatever order the packets come in.
            let sequence = 60_000u16.wrapping_add((frame / PACKET) as u16);
            Packetizer::new(97, Encoding::L24, channels, 0x1234, sequence).packet(
                FIRST.wrapping_add(frame),
                &audio,
                &mut bytes,
            );
            let _ = receiver.push(&bytes, 0, None);
            next += 1;
        }
        let target = play_s * RATE as f64 + PHASE - OFFSET + step_frames(play_s);
        let whole = target.floor();
        playout.render(
            &mut reader,
            (FIRST.wrapping_add(whole as u32), target - whole),
            &mut out,
        );
        for value in &out {
            for byte in value.to_bits().to_le_bytes() {
                hash ^= byte as u64;
                hash = hash.wrapping_mul(0x0100_0000_01b3);
            }
        }
    }
    (hash, playout.stats().resyncs)
}

#[test]
fn what_is_played_is_what_was_played_before_it_was_counted() {
    let print = std::env::var_os("PARADISO_PRINT_HASHES").is_some();
    for (channels, device_rate, block, pinned) in PINNED {
        let (hash, resyncs) = hash_of(channels, device_rate, block);
        let at = format!("{channels} ch at {device_rate} Hz, {block}-frame blocks");
        if print {
            println!("({channels}, {device_rate}, {block}, {hash:#018x}), // {resyncs} resyncs");
            continue;
        }
        // The steps were jumped, not steered out.
        assert!(resyncs >= 2, "{at}: {resyncs} resyncs");
        assert_eq!(hash, pinned, "{at}: {hash:#018x}");
    }
}
