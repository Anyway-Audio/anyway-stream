// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! `paradiso::receiver::Receiver`: AM824 and F32 streams of arbitrary
//! payloads, with arbitrary sequence numbers, timestamps and SSRCs (the
//! reorderings, duplicates, restarts and other senders a network can
//! bring), and, for AM824, a `StatusReader` read between packets. Never
//! panics; what the ring holds is finite, and for F32 never subnormal;
//! the packet count never goes down; every pair state and block read is
//! one the reader can make. AM824 fails closed: a packet that was stored
//! holds exactly +0.0 in the ring for every AES3 signal muted before or
//! after it, and for every signal if it was from the old stream.

#![no_main]

use libfuzzer_sys::fuzz_target;
use paradiso::proto::pcm::Encoding;
use paradiso::receiver::{Receiver, ReceiverConfig};

const RING_FRAMES: usize = 1024;

fuzz_target!(|data: &[u8]| {
    let [mode, rest @ ..] = data else {
        return;
    };
    let (encoding, pt) = if mode & 1 == 0 {
        (Encoding::Am824, 121)
    } else {
        (Encoding::F32, 122)
    };
    let channels = 1 + (*mode >> 1) as usize % 8;
    let mut receiver = Receiver::new(ReceiverConfig::new(
        pt,
        encoding,
        channels,
        48_000,
        RING_FRAMES,
    ));
    let status = receiver.status_reader();
    assert_eq!(status.is_some(), encoding == Encoding::Am824);
    let mut ring = receiver.reader();
    let mut audio = vec![0f32; 64 * channels];
    let (mut sequence, mut timestamp) = (0u16, 0u32);
    let mut packets = 0;
    let mut packet = Vec::with_capacity(12 + 255);
    let mut rest = rest;
    // Records: a control byte, a sequence step, a timestamp step (two
    // bytes, signed), a length, then that many payload bytes.
    while let [control, sequence_step, t0, t1, length, tail @ ..] = rest {
        let length = (*length as usize).min(tail.len());
        let (payload, next) = tail.split_at(length);
        rest = next;
        sequence = sequence.wrapping_add(u16::from(*sequence_step));
        timestamp = timestamp.wrapping_add(i16::from_be_bytes([*t0, *t1]) as i32 as u32);
        // One of four senders, so that SSRC changes come and go.
        let ssrc = 0x1000 + u32::from(control & 3);
        // Now and then another payload type, refused.
        let pt = if control & 0x80 != 0 { 97 } else { pt };
        packet.clear();
        packet.extend_from_slice(&[0x80, pt]);
        packet.extend_from_slice(&sequence.to_be_bytes());
        packet.extend_from_slice(&timestamp.to_be_bytes());
        packet.extend_from_slice(&ssrc.to_be_bytes());
        packet.extend_from_slice(payload);
        let muted_before: Vec<bool> = status
            .iter()
            .flat_map(|s| (0..s.pairs()).map(|k| s.pair(k).muted()))
            .collect();
        let old_before = receiver.counts().old_stream;
        let taken = receiver.push(&packet, i64::from(timestamp) * 20_833, None);
        let old = receiver.counts().old_stream > old_before;
        if let (Some(status), Ok(Some(at))) = (&status, taken) {
            let frames = (payload.len() / (4 * channels)).min(64);
            let stored = &mut audio[..frames * channels];
            ring.read(at, stored);
            for (i, sample) in stored.iter().enumerate() {
                let k = i % channels / 2;
                if old || muted_before[k] || status.pair(k).muted() {
                    assert_eq!(
                        sample.to_bits(),
                        0,
                        "signal {k} muted, but sample {i} of the packet at {at} is {sample}"
                    );
                }
            }
        }
        if control & 0x40 != 0 {
            receiver.reset();
        }
        let counts = receiver.counts();
        assert!(counts.packets >= packets);
        packets = counts.packets;
        assert_eq!(counts.am824.is_some(), encoding == Encoding::Am824);
        if let Some(status) = &status {
            for k in 0..status.sequences() {
                let _ = status.try_read(k);
            }
            for k in 0..status.pairs() {
                let _ = status.pair(k).muted();
            }
            let am824 = counts.am824.expect("AM824 counts");
            assert!(am824.muted_pairs <= status.pairs() as u64);
        }
        if let Some(head) = ring.head() {
            ring.read(head.wrapping_sub(64), &mut audio);
            for sample in &audio {
                assert!(sample.is_finite(), "{sample}");
                if encoding == Encoding::F32 {
                    assert!(!sample.is_subnormal(), "{sample}");
                }
                if encoding == Encoding::Am824 {
                    assert!((-1.0..1.0).contains(sample), "{sample}");
                }
            }
        }
    }
});
