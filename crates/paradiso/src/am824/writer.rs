// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Writes AM824 payloads from PCM, generating the AES3 framing.

use super::status::{parity_bit, ChannelStatus};
use super::BLOCK_FRAMES;

/// Makes AM824 payloads (SMPTE ST 2110-31 5.4) from linear PCM, writing
/// valid AES3 framing around each sample. Paradiso has no AES3 input, so
/// what it sends is always PCM:
///
/// * DATA24: the sample as L24.
/// * F: 1 on each frame's first subframe, 0 on its second.
/// * B: 1 on subframe 1 only, in block frame 0 of each AES3 signal: the
///   frame whose media frame count is a multiple of 192 (`rem_euclid`, so
///   negative counts keep the phase). Never on subframe 2, never with F = 0
///   (ST 2110-31 5.4 note 1; AES3-3 7.2 and clause 8).
/// * V: 0, fit for conversion (AES3-1 6.1). U: 0 (AES3-2 clause 4).
/// * C: one channel-status block per AES3 signal, carried alike by both its
///   subframes from the same frame (AES3-3 clause 8): bit n of the block in
///   block frame n.
/// * P: even parity over timeslots 4 to 31 (AES3-3 4.9).
///
/// The block phase follows the 64-bit media frame count, not the RTP
/// timestamp: 2^32 is not a multiple of 192, so a phase taken from the
/// timestamp would cut a block short at each wrap.
pub struct Am824Writer {
    channels: usize,
    /// One block per AES3 signal (pair of subframes), its CRCC set.
    status: Box<[ChannelStatus]>,
}

impl Am824Writer {
    /// A writer for `channels` subframe sequences (`channels / 2` AES3
    /// signals), each signal carrying `status`. A professional block gets
    /// its CRCC (byte 23) computed here, as AES3-2 5.5.11 requires one to
    /// be right always.
    ///
    /// # Panics
    ///
    /// If `channels` is 0 or odd: ST 2110-31 6.1 sends whole AES3 signals.
    pub fn new(channels: u16, status: ChannelStatus) -> Am824Writer {
        assert!(
            channels > 0 && channels.is_multiple_of(2),
            "AM824 is sent as whole AES3 signals: an even number of subframe sequences"
        );
        let status = if status.professional() {
            status.with_crc()
        } else {
            status
        };
        Am824Writer {
            channels: channels as usize,
            status: vec![status; channels as usize / 2].into_boxed_slice(),
        }
    }

    /// The subframe sequences written in each frame.
    pub fn channels(&self) -> usize {
        self.channels
    }

    /// The channel-status block AES3 signal `pair` carries.
    pub fn status(&self, pair: usize) -> Option<ChannelStatus> {
        self.status.get(pair).copied()
    }

    /// Writes as many whole frames as fit in both `samples` (interleaved,
    /// `channels` a frame) and `out` (4 bytes a subframe), the first being
    /// media frame `first_frame`. Returns the bytes written. Allocates
    /// nothing.
    pub fn write(&mut self, first_frame: i64, samples: &[f32], out: &mut [u8]) -> usize {
        let channels = self.channels;
        let frames = (samples.len() / channels).min(out.len() / (4 * channels));
        let words = out.as_chunks_mut::<4>().0;
        for frame in 0..frames {
            let phase = first_frame
                .wrapping_add(frame as i64)
                .rem_euclid(BLOCK_FRAMES as i64) as usize;
            for channel in 0..channels {
                let at = frame * channels + channel;
                let data = l24(samples[at]);
                let first = channel.is_multiple_of(2);
                let c = self.status[channel / 2].bit(phase);
                let p = parity_bit(data, false, false, c);
                let word = u32::from(first && phase == 0) << 29
                    | u32::from(first) << 28
                    | u32::from(p) << 27
                    | u32::from(c) << 26
                    | data;
                words[at] = word.to_be_bytes();
            }
        }
        frames * channels * 4
    }
}

/// A sample as a 24-bit two's complement value, as L24 encodes it: scaled
/// by 2^23, rounded, clipped to full scale.
fn l24(sample: f32) -> u32 {
    let value = (sample * 8_388_608.0)
        .round()
        .clamp(-8_388_608.0, 8_388_607.0) as i32;
    value as u32 & 0x00ff_ffff
}

#[cfg(test)]
mod tests {
    use super::super::status::parity_ok;
    use super::*;
    use paradiso_proto::am824::Subframe;
    use paradiso_proto::pcm::{self, Encoding};

    fn words(bytes: &[u8]) -> Vec<Subframe> {
        bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|w| Subframe::from_bytes(*w))
            .collect()
    }

    /// Writes `frames` frames from media frame `first`, in packets of
    /// `per_packet`, and returns the words.
    fn run(channels: u16, first: i64, frames: usize, per_packet: usize) -> Vec<Subframe> {
        let mut w = Am824Writer::new(channels, ChannelStatus::professional_pcm(48_000).unwrap());
        let ch = channels as usize;
        let mut all = Vec::new();
        let mut done = 0;
        while done < frames {
            let n = per_packet.min(frames - done);
            let samples: Vec<f32> = (0..n * ch)
                .map(|i| ((done * ch + i) % 1000) as f32 / 4096.0 - 0.1)
                .collect();
            let mut out = vec![0u8; n * ch * 4];
            assert_eq!(w.write(first + done as i64, &samples, &mut out), out.len());
            all.extend(words(&out));
            done += n;
        }
        all
    }

    /// The frames of `words` (of `channels` subframes each) where B is set
    /// in subframe sequence `sequence`.
    fn b_frames(words: &[Subframe], channels: usize, sequence: usize) -> Vec<usize> {
        words
            .iter()
            .enumerate()
            .filter(|(i, w)| i % channels == sequence && w.block_start)
            .map(|(i, _)| i / channels)
            .collect()
    }

    #[test]
    fn b_is_on_subframe_1_only_at_multiples_of_192() {
        for (first, per_packet) in [(0i64, 48usize), (5, 6), (-500, 48), (-1, 7), (191, 48)] {
            let channels = 6;
            let words = run(channels, first, 1_000, per_packet);
            for sequence in 0..6 {
                let bs = b_frames(&words, 6, sequence);
                if sequence % 2 == 1 {
                    assert!(bs.is_empty(), "never on subframe 2");
                    continue;
                }
                let want: Vec<usize> = (0..1_000)
                    .filter(|&f| (first + f as i64).rem_euclid(192) == 0)
                    .collect();
                assert_eq!(bs, want, "first {first}, sequence {sequence}");
                // Blocks are always 192 frames.
                for pair in bs.windows(2) {
                    assert_eq!(pair[1] - pair[0], 192);
                }
            }
            for w in &words {
                assert!(!w.block_start || w.frame_start, "never B with F = 0");
            }
        }
    }

    /// Frame counts near and past 2^32 (where an RTP timestamp wraps) and
    /// near i64's ends keep 192-frame blocks.
    #[test]
    fn blocks_stay_192_frames_across_a_timestamp_wrap_and_at_extremes() {
        for first in [
            (1i64 << 32) - 300,
            (1i64 << 33) - 100,
            -(1i64 << 32) - 7,
            i64::MAX - 700,
            i64::MIN + 3,
        ] {
            let words = run(2, first, 600, 48);
            let bs = b_frames(&words, 2, 0);
            assert!(!bs.is_empty());
            for f in &bs {
                assert_eq!((first.wrapping_add(*f as i64)).rem_euclid(192), 0);
            }
            for pair in bs.windows(2) {
                assert_eq!(pair[1] - pair[0], 192, "first {first}");
            }
        }
        // A 32-bit timestamp would have cut a block: 2^32 mod 192 = 64.
        assert_eq!((1u64 << 32) % 192, 64);
    }

    #[test]
    fn f_alternates_and_every_packet_starts_with_f() {
        let mut w = Am824Writer::new(4, ChannelStatus::professional_pcm(48_000).unwrap());
        for first in [0i64, 7, 200, -3] {
            let mut out = vec![0u8; 6 * 4 * 4];
            w.write(first, &[0.25; 24], &mut out);
            let ws = words(&out);
            assert!(ws[0].frame_start, "first word of the packet");
            for (i, s) in ws.iter().enumerate() {
                assert_eq!(s.frame_start, i.is_multiple_of(2), "word {i}");
            }
        }
    }

    #[test]
    fn parity_is_even_v_and_u_are_zero_and_data_is_l24() {
        let written = run(2, -40, 500, 48);
        for (i, s) in written.iter().enumerate() {
            assert!(parity_ok(*s), "word {i}");
            assert!(!s.validity && !s.user, "word {i}");
        }
        // DATA24 is exactly what L24 would carry.
        let samples = [0.5, -0.5, 1.0, -1.0, 1.0 / 8_388_608.0, 2.0, f32::NAN, -3.0];
        let mut w = Am824Writer::new(2, ChannelStatus::professional_pcm(48_000).unwrap());
        let mut out = [0u8; 32];
        assert_eq!(w.write(1, &samples, &mut out), 32);
        let mut l24 = [0u8; 24];
        pcm::encode_f32(Encoding::L24, &samples, &mut l24);
        for (s, want) in words(&out).iter().zip(l24.as_chunks::<3>().0) {
            assert_eq!(s.data.to_be_bytes()[1..], *want);
        }
    }

    /// Both subframes of each signal carry the block, from the same frame:
    /// C of block frame n is bit n of the block.
    #[test]
    fn c_carries_the_block_in_both_subframes() {
        let status = ChannelStatus::professional_pcm(44_100).unwrap();
        let mut w = Am824Writer::new(2, status);
        let mut out = vec![0u8; 400 * 2 * 4];
        w.write(-192 * 3 + 10, &vec![0.0; 800], &mut out);
        let ws = words(&out);
        let start = b_frames(&ws, 2, 0)[0];
        for sequence in 0..2 {
            let mut bytes = [0u8; 24];
            for n in 0..192 {
                if ws[(start + n) * 2 + sequence].channel_status {
                    bytes[n / 8] |= 1 << (n % 8);
                }
            }
            assert_eq!(ChannelStatus(bytes), status, "sequence {sequence}");
        }
    }

    #[test]
    fn a_professional_block_is_given_its_crcc() {
        let mut bytes = ChannelStatus::professional_pcm(96_000).unwrap().0;
        bytes[23] = 0;
        let w = Am824Writer::new(2, ChannelStatus(bytes));
        assert_eq!(w.status(0).unwrap().0[23], 0xcc);
        assert_eq!(w.status(1), None);
        // A consumer block is written as it is.
        let consumer = ChannelStatus([0u8; 24]);
        assert_eq!(Am824Writer::new(2, consumer).status(0), Some(consumer));
    }

    #[test]
    fn only_whole_frames_are_written() {
        let mut w = Am824Writer::new(2, ChannelStatus::professional_pcm(48_000).unwrap());
        let mut out = [0xaau8; 20];
        assert_eq!(w.write(0, &[0.0; 8], &mut out), 16);
        assert_eq!(out[16..], [0xaa; 4]);
        assert_eq!(w.write(0, &[0.0; 3], &mut out), 8);
        assert_eq!(w.write(0, &[], &mut out), 0);
    }

    #[test]
    #[should_panic(expected = "even number")]
    fn odd_channels_are_refused() {
        Am824Writer::new(3, ChannelStatus::professional_pcm(48_000).unwrap());
    }

    /// `write` allocates nothing. (The count is per thread.)
    #[test]
    fn write_allocates_nothing() {
        use crate::send_session::tests::counting::{COUNTING, EVENTS};
        use std::cell::Cell;
        let mut w = Am824Writer::new(60, ChannelStatus::professional_pcm(48_000).unwrap());
        let samples = vec![0.3f32; 60 * 6];
        let mut out = vec![0u8; 60 * 6 * 4];
        let before = EVENTS.with(Cell::get);
        COUNTING.with(|c| c.set(true));
        for n in 0..1_000i64 {
            w.write(n * 6 - 3_000, &samples, &mut out);
        }
        COUNTING.with(|c| c.set(false));
        assert_eq!(EVENTS.with(Cell::get) - before, 0);
    }
}
