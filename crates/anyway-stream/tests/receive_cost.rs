// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! What the receiving thread pays for each packet, for 64 channels of L24
//! at 48 kHz: one stream of 64 channels in packets of 125 µs, and eight of
//! 8 channels in packets of 1 ms.
//!
//! `nice cargo test --release -p anyway-stream --test receive_cost -- --ignored --nocapture`

use std::time::Instant;

use anyway_stream::proto::pcm::Encoding;
use anyway_stream::receiver::{Receiver, ReceiverConfig};
use anyway_stream::sender::Packetizer;

#[test]
#[ignore = "a measurement: prints its figures"]
fn sixty_four_channels() {
    for (streams, channels, frames) in [(1, 64, 6), (8, 8, 48)] {
        let config = ReceiverConfig::new(97, Encoding::L24, channels, 48_000, 8_192);
        let mut receivers: Vec<_> = (0..streams).map(|_| Receiver::new(config)).collect();
        let audio = vec![0.25f32; frames * channels];
        let mut packetizer = Packetizer::new(97, Encoding::L24, channels, 7, 0);
        // A second of audio, a round; the numbers go on from round to round.
        let packets = 48_000 / frames;
        let mut costs = Vec::new();
        let mut buf = Vec::new();
        for round in 0..200usize {
            let made: Vec<Vec<u8>> = (0..packets)
                .map(|n| {
                    let timestamp = ((round * packets + n) * frames) as u32;
                    packetizer.packet(timestamp, &audio, &mut buf);
                    buf.clone()
                })
                .collect();
            let start = Instant::now();
            for (n, packet) in made.iter().enumerate() {
                let at = (round * packets + n) as i64 * frames as i64 * 1_000_000 / 48;
                for r in &mut receivers {
                    r.push(packet, at, None).unwrap();
                }
            }
            costs.push(start.elapsed().as_nanos() as f64);
        }
        costs.sort_by(f64::total_cmp);
        let each = (packets * streams) as f64;
        println!(
            "{streams} stream(s) of {channels}: {:.1} ns a packet (median of 200 s of audio), \
             {:.1} (least); {:.3} % of one processor",
            costs[100] / each,
            costs[0] / each,
            costs[100] / 1e7
        );
    }
}
