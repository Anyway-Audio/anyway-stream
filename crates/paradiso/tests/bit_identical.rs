// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! What a playout plays, pinned bit for bit: a 48 kHz stream with lost
//! packets, a stall and steps of the target both ways, and one through
//! every kind of restart, played at several channel counts, device rates
//! and block sizes, hashed. The hashes were
//! made with the code before playout counted what it played (commit
//! 1370410), so the counting is shown to change nothing that is played.
//! The two 44.1 kHz rows with 512-frame blocks were made again when the
//! 44.1 kHz kernel went from 64 taps to 96 (`resample::TAPS` 64 to 96);
//! every 48 and 96 kHz row kept its hash through that change, so the
//! wider reach changes nothing played at those rates. The 8-channel
//! 44.1 kHz row with 4096-frame blocks hashed silence only until then
//! (its blocks were longer than the offset); it now plays further behind
//! (see `hash_of`) and was pinned again, and every row must play at least
//! a quarter of its samples as audio, not zero.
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

/// The stream's rate in the rows of [`PINNED`] and [`PINNED_RESTARTS`].
const RATE: u32 = 48_000;
/// The link offset, in ms.
const OFFSET_MS: f64 = 30.0;
const PHASE: f64 = 0.3;
const SECONDS: f64 = 2.5;
const FIRST: u32 = u32::MAX - 30_000;

/// (channels, device rate, block, hash of every sample played).
const PINNED: [(usize, u32, usize, u64); 7] = [
    (2, 48_000, 1, 0x00b3_67c4_d488_12e8),
    (2, 48_000, 32, 0xda74_2ce7_a71a_6271),
    (2, 44_100, 512, 0x0773_1845_b83e_81a2),
    (8, 44_100, 4096, 0xd806_e151_3365_2023),
    (1, 96_000, 333, 0x6e21_b604_2aa8_5ccb),
    (64, 48_000, 512, 0x254a_07e1_cacb_1046),
    (2, 96_000, 64, 0x00b6_e01e_47b3_c175),
];

/// (stream rate, channels, device rate, block, hash): streams at other
/// rates than 48 kHz, first made with the code before the playout halved
/// a fast stream ahead of its kernel (commit 4dc824f). The seven whose
/// stream is at least twice the card's rate were made again when it did,
/// on purpose: they go through the halfbands now. 44.1 to 48 kHz and 96 to
/// 96 kHz kept their hashes, as did every 48 kHz row above.
const PINNED_RATES: [(u32, usize, u32, usize, u64); 10] = [
    (44_100, 2, 48_000, 512, 0x98d9_cd2f_d8ec_4e77),
    (96_000, 2, 96_000, 512, 0xd6f7_71d7_057e_994c),
    (96_000, 2, 48_000, 512, 0x42e4_16b4_b287_302f),
    (192_000, 2, 48_000, 512, 0x3f7c_12f5_2ddc_ef66),
    (192_000, 2, 96_000, 512, 0xee15_089e_5887_83dd),
    (88_200, 2, 44_100, 512, 0x7ffa_42ac_8a96_8926),
    (176_400, 2, 44_100, 512, 0x5f67_78f0_aa04_da14),
    (96_000, 2, 44_100, 512, 0xa412_1cf0_0b87_a6b9),
    (192_000, 2, 44_100, 512, 0x303f_b7a8_1709_59ee),
    // Across families: halved to 44.1 kHz, then read up to 48 kHz.
    (88_200, 2, 48_000, 512, 0xde08_fb0c_d5a6_1f37),
];

/// The same, for [`restarts`].
const PINNED_RESTARTS: [(usize, u32, usize, u64); 3] = [
    (2, 48_000, 32, 0x4ae6_52af_70e2_77aa),
    (2, 44_100, 512, 0x34dd_0b31_9844_f780),
    // Halved, to 24 kHz, then read down to 22.05 kHz.
    (2, 22_050, 256, 0x4371_39a8_77b2_c8bf),
];

/// A value for each sample that is unlike its neighbours.
fn sample(frame: u32, channel: usize) -> f32 {
    let mixed = frame
        .wrapping_mul(2_654_435_761)
        .wrapping_add(channel as u32 * 40_503);
    (mixed >> 16) as f32 / 32_768.0 - 1.0
}

/// One packet as sent: when it arrives, from whom, its sequence number,
/// and its first frame since `FIRST` (its timestamp less `FIRST`), which
/// also says what audio it carries.
struct Sent {
    arrival_s: f64,
    ssrc: u32,
    sequence: u16,
    frame: u32,
}

/// Frames in a packet: 1 ms, or the whole frames in it at 44.1 kHz and
/// its multiples.
fn packet(rate: u32) -> u32 {
    rate / 1000
}

/// Packets sent: the 2.5 s played, and 100 ms more.
fn packets(rate: u32) -> u32 {
    ((SECONDS + 0.1) * rate as f64 / packet(rate) as f64).round() as u32
}

fn on_time(frame: u32, rate: u32) -> f64 {
    (frame + packet(rate)) as f64 / rate as f64 + 0.001
}

/// A steady stream but for two holes and a stall, its sequence number
/// following its timestamp.
fn holes_and_a_stall(rate: u32) -> Vec<Sent> {
    (0..packets(rate))
        .filter_map(|ms| {
            let frame = ms * packet(rate);
            let arrival_s = match ms {
                500..505 | 900..930 => return None,
                1200..1260 => 1.3,
                _ => on_time(frame, rate),
            };
            Some(Sent {
                arrival_s,
                ssrc: 0x1234,
                sequence: 60_000u16.wrapping_add(ms as u16),
                frame,
            })
        })
        .collect()
}

/// Every way the receiver forgets or re-follows a stream: a new SSRC at
/// 0.8 s; new sequence numbers at 1.2 s, with six packets of the old
/// numbers coming after and two of them twice; and at 1.7 s timestamps
/// that jump 1.5 s back, too old to store until the receiver lets go.
fn restarts(rate: u32) -> Vec<Sent> {
    let mut sent = Vec::new();
    for ms in 0..packets(rate) {
        let frame = ms * packet(rate);
        let (ssrc, sequence) = match ms {
            0..800 => (0x1234, 60_000u16.wrapping_add(ms as u16)),
            800..1200 => (0x5678, 7_000 + ms as u16),
            _ => (0x5678, 30_000 + ms as u16),
        };
        let (frame, arrival_s) = match ms {
            1190..1196 => (frame, 1.25),
            1700.. => ((ms - 1500) * packet(rate), on_time(frame, rate)),
            _ => (frame, on_time(frame, rate)),
        };
        sent.push(Sent {
            arrival_s,
            ssrc,
            sequence,
            frame,
        });
        if (1180..1182).contains(&ms) {
            sent.push(Sent {
                arrival_s: 1.26,
                ssrc,
                sequence,
                frame,
            });
        }
    }
    sent
}

/// Where the target is moved from the steady one at `play_s`: 5 ms on,
/// 5 ms back, then 100 ms on.
fn step_frames(play_s: f64, rate: u32) -> f64 {
    let ms = match play_s {
        s if s >= 2.2 => 100.0,
        s if s >= 1.9 => 0.0,
        s if s >= 1.6 => 5.0,
        _ => 0.0,
    };
    rate as f64 * ms / 1000.0
}

fn hash_of(
    mut packets: Vec<Sent>,
    stream_rate: u32,
    steps: bool,
    channels: usize,
    device_rate: u32,
    block: usize,
) -> (u64, u64, f64) {
    let mut receiver = Receiver::new(ReceiverConfig::new(
        97,
        Encoding::L24,
        channels,
        stream_rate,
        stream_rate as usize / 2,
    ));
    let mut reader = receiver.reader();
    let mut playout = Playout::new(channels, stream_rate, device_rate);
    let rate = stream_rate as f64;
    packets.sort_by(|a, b| a.arrival_s.total_cmp(&b.arrival_s));
    let mut audio = vec![0f32; packet(stream_rate) as usize * channels];
    let mut bytes = Vec::new();
    let mut next = 0;
    let lead_s = block as f64 / device_rate as f64 + 0.001;
    // Packets reach the receiver a block's length (`lead_s`) before they
    // play, so an offset shorter than that reads only silence. A row whose
    // lead is longer than OFFSET is played that lead plus 110 ms behind
    // (room for the 100 ms step, and 10 ms), so that most of what it plays
    // is audio as in the other rows; every other row keeps OFFSET (and its
    // hash).
    let lead_frames = (lead_s * rate).ceil();
    let offset = rate * OFFSET_MS / 1000.0;
    let offset = if lead_frames < offset {
        offset
    } else {
        lead_frames + rate * 110.0 / 1000.0
    };
    let blocks = (SECONDS * device_rate as f64) as u64 / block as u64;
    let mut out = vec![0f32; block * channels];
    // FNV-1a, 64-bit.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut sounding = 0u64;
    for n in 0..blocks {
        let play_s = 0.25 + (n * block as u64) as f64 / device_rate as f64;
        while next < packets.len() && packets[next].arrival_s <= play_s - lead_s {
            let p = &packets[next];
            for (index, slot) in audio.iter_mut().enumerate() {
                *slot = sample(p.frame + (index / channels) as u32, index % channels);
            }
            Packetizer::new(97, Encoding::L24, channels, p.ssrc, p.sequence).packet(
                FIRST.wrapping_add(p.frame),
                &audio,
                &mut bytes,
            );
            let _ = receiver.push(&bytes, 0, None);
            next += 1;
        }
        let step = if steps {
            step_frames(play_s, stream_rate)
        } else {
            0.0
        };
        let target = play_s * rate + PHASE - offset + step;
        let whole = target.floor();
        playout.render(
            &mut reader,
            (FIRST.wrapping_add(whole as u32), target - whole),
            &mut out,
        );
        for value in &out {
            sounding += u64::from(*value != 0.0);
            for byte in value.to_bits().to_le_bytes() {
                hash ^= byte as u64;
                hash = hash.wrapping_mul(0x0100_0000_01b3);
            }
        }
    }
    let share = sounding as f64 / (blocks as f64 * (block * channels) as f64);
    (hash, playout.stats().resyncs, share)
}

#[test]
fn what_is_played_is_what_was_played_before_it_was_counted() {
    let print = std::env::var_os("PARADISO_PRINT_HASHES").is_some();
    for (channels, device_rate, block, pinned) in PINNED {
        let (hash, resyncs, share) = hash_of(
            holes_and_a_stall(RATE),
            RATE,
            true,
            channels,
            device_rate,
            block,
        );
        let at = format!("{channels} ch at {device_rate} Hz, {block}-frame blocks");
        if print {
            println!(
                "({channels}, {device_rate}, {block}, {hash:#018x}), // {resyncs} resyncs, {:.1}% not zero",
                share * 100.0
            );
        }
        // A hash of silence pins nothing about what is played. Each row
        // plays 57 to 80% of its samples as audio.
        assert!(
            share >= 0.25,
            "{at}: only {:.1}% of samples not zero",
            share * 100.0
        );
        if print {
            continue;
        }
        // The steps were jumped, not steered out.
        assert!(resyncs >= 2, "{at}: {resyncs} resyncs");
        assert_eq!(hash, pinned, "{at}: {hash:#018x}");
    }
}

#[test]
fn what_is_played_across_restarts_is_what_was_played_before() {
    let print = std::env::var_os("PARADISO_PRINT_HASHES").is_some();
    for (channels, device_rate, block, pinned) in PINNED_RESTARTS {
        let (hash, _, share) = hash_of(restarts(RATE), RATE, false, channels, device_rate, block);
        let at = format!("{channels} ch at {device_rate} Hz, {block}-frame blocks");
        if print {
            println!(
                "restarts: ({channels}, {device_rate}, {block}, {hash:#018x}), // {:.1}% not zero",
                share * 100.0
            );
        }
        assert!(
            share >= 0.25,
            "{at}: only {:.1}% of samples not zero",
            share * 100.0
        );
        if print {
            continue;
        }
        assert_eq!(hash, pinned, "{at}: {hash:#018x}");
    }
}

#[test]
fn what_is_played_from_streams_at_other_rates_is_pinned() {
    let print = std::env::var_os("PARADISO_PRINT_HASHES").is_some();
    for (stream_rate, channels, device_rate, block, pinned) in PINNED_RATES {
        let (hash, resyncs, share) = hash_of(
            holes_and_a_stall(stream_rate),
            stream_rate,
            true,
            channels,
            device_rate,
            block,
        );
        let at =
            format!("{stream_rate} Hz to {device_rate} Hz, {channels} ch, {block}-frame blocks");
        if print {
            println!(
                "({stream_rate}, {channels}, {device_rate}, {block}, {hash:#018x}), // {resyncs} resyncs, {:.1}% not zero",
                share * 100.0
            );
        }
        assert!(
            share >= 0.25,
            "{at}: only {:.1}% of samples not zero",
            share * 100.0
        );
        if print {
            continue;
        }
        assert!(resyncs >= 2, "{at}: {resyncs} resyncs");
        assert_eq!(hash, pinned, "{at}: {hash:#018x}");
    }
}
