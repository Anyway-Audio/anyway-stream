// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Tests of [`Am824Reader`] on synthesised AES3 streams.

use std::collections::HashMap;
use std::sync::Arc;

use anyway_stream_proto::am824::Subframe;

use super::super::board::{FallbackReason, PairReason, PairState, StatusBoard, StatusReader};
use super::super::status::{parity_bit, ChannelStatus};
use super::super::writer::Am824Writer;
use super::*;

const B: i64 = BLOCK_FRAMES as i64;

fn pcm_status() -> ChannelStatus {
    ChannelStatus::professional_pcm(48_000).unwrap()
}

/// Professional, not linear PCM (byte 0 bits 0 and 1), as ST 337 6.2 asks
/// of a data channel, with its CRCC.
fn data_status() -> ChannelStatus {
    let mut bytes = pcm_status().0;
    bytes[0] |= 0x02;
    ChannelStatus(bytes).with_crc()
}

fn bad_crc(status: ChannelStatus) -> ChannelStatus {
    let mut bytes = status.0;
    bytes[23] ^= 0x5a;
    ChannelStatus(bytes)
}

/// PCM for frame `f` of sequence `s`: never zero, and never quiet in the
/// ST 337 sense (bits 4 to 23 never all zero).
fn pcm_data(f: i64, s: usize) -> u32 {
    0x01_0000 + (f.rem_euclid(50_000) as u32) * 8 + s as u32
}

fn sample_of(data: u32) -> f32 {
    Subframe::new(data).sample() as f32 / 8_388_608.0
}

/// A synthetic stream: per sequence, the channel-status block carried,
/// where its B fall and where its C block starts, and its V bits.
#[derive(Clone)]
struct Gen {
    ch: usize,
    status: Vec<ChannelStatus>,
    b_on: Vec<bool>,
    b_shift: Vec<i64>,
    c_shift: Vec<i64>,
    v: fn(i64, usize) -> bool,
    data: HashMap<(i64, usize), u32>,
    stray_b: Vec<(i64, usize)>,
}

impl Gen {
    /// Conforming AES3: B on subframe 1 only, C of both subframes from it.
    fn conforming(ch: usize) -> Gen {
        Gen {
            ch,
            status: vec![pcm_status(); ch],
            b_on: (0..ch).map(|s| s.is_multiple_of(2)).collect(),
            b_shift: vec![0; ch],
            c_shift: vec![0; ch],
            v: |_, _| false,
            data: HashMap::new(),
            stray_b: Vec::new(),
        }
    }

    fn data(&self, f: i64, s: usize) -> u32 {
        self.data
            .get(&(f, s))
            .copied()
            .unwrap_or_else(|| pcm_data(f, s))
    }

    fn word(&self, f: i64, s: usize) -> [u8; 4] {
        let b = (self.b_on[s] && (f - self.b_shift[s]).rem_euclid(B) == 0)
            || self.stray_b.contains(&(f, s));
        let c = self.status[s].bit((f - self.c_shift[s]).rem_euclid(B) as usize);
        let v = (self.v)(f, s);
        let data = self.data(f, s);
        let mut w = Subframe::new(data);
        w.block_start = b;
        w.frame_start = s.is_multiple_of(2);
        w.channel_status = c;
        w.validity = v;
        w.parity = parity_bit(data, v, false, c);
        w.to_bytes()
    }

    fn payload(&self, first: i64, frames: usize) -> Vec<u8> {
        (0..frames as i64)
            .flat_map(|f| (0..self.ch).flat_map(move |s| self.word(first + f, s)))
            .collect()
    }

    /// ST 337 Pa, Pb, Pc and Pd in four consecutive words of sequence `s`
    /// from frame `f` (subframe mode).
    fn subframe_burst(&mut self, f: i64, s: usize, pa: u32, pb: u32, mode: u8) {
        self.data.insert((f, s), pa);
        self.data.insert((f + 1, s), pb);
        self.data.insert((f + 2, s), u32::from(mode) << 13 | 0x1f);
        self.data.insert((f + 3, s), 0x00_0400);
    }

    /// Pa and Pb in frame `f` of signal `k`, Pc and Pd in the next (frame
    /// mode).
    fn frame_burst(&mut self, f: i64, k: usize, pa: u32, pb: u32, mode: u8) {
        self.data.insert((f, 2 * k), pa);
        self.data.insert((f, 2 * k + 1), pb);
        self.data
            .insert((f + 1, 2 * k), u32::from(mode) << 13 | 0x1f);
        self.data.insert((f + 1, 2 * k + 1), 0x00_0400);
    }

    /// Words with DATA24 bits 4 to 23 zero before frame `f` in sequence `s`.
    fn quiet(&mut self, f: i64, s: usize, words: i64) {
        for g in f - words..f {
            self.data.insert((g, s), 0x00_0003);
        }
    }
}

/// A reader and a status reader.
struct Rig {
    r: Am824Reader,
    status: StatusReader,
    ch: usize,
}

impl Rig {
    fn new(ch: usize) -> Rig {
        let board = Arc::new(StatusBoard::new(ch as u16));
        Rig {
            r: Am824Reader::new(ch as u16, board.clone()),
            status: StatusReader::new(board),
            ch,
        }
    }

    fn packet(&mut self, g: &Gen, first: i64, frames: usize) -> Vec<f32> {
        let payload = g.payload(first, frames);
        let mut out = vec![9.0; frames * self.ch];
        assert_eq!(self.r.read(first as u32, &payload, &mut out), out.len());
        out
    }

    /// Packets of `fpp` frames from `from` up to `to`, skipping those
    /// whose first frame `drop` names. Returns what came out of each frame
    /// heard, per sequence: `None` where dropped.
    fn play(
        &mut self,
        g: &Gen,
        from: i64,
        to: i64,
        fpp: usize,
        drop: impl Fn(i64) -> bool,
    ) -> Vec<Option<Vec<f32>>> {
        let mut frames = Vec::new();
        let mut f = from;
        while f < to {
            if drop(f) {
                frames.extend((0..fpp).map(|_| None));
            } else {
                let out = self.packet(g, f, fpp);
                frames.extend(out.chunks(self.ch).map(|c| Some(c.to_vec())));
            }
            f += fpp as i64;
        }
        frames
    }

    fn pair(&self, k: usize) -> PairState {
        self.status.pair(k)
    }

    fn counts(&self) -> Am824Counts {
        self.r.counts()
    }
}

/// The index of the first frame where sequence `s` is heard (not muted),
/// from which it stays heard; checked against the data sent.
fn audible_from(frames: &[Option<Vec<f32>>], g: &Gen, from: i64, s: usize) -> Option<usize> {
    let mut first = None;
    for (i, frame) in frames.iter().enumerate() {
        let Some(frame) = frame else { continue };
        let heard = frame[s] != 0.0;
        if heard {
            assert_eq!(frame[s], sample_of(g.data(from + i as i64, s)), "frame {i}");
            first.get_or_insert(i);
        } else if first.is_some() {
            first = None;
        }
    }
    first
}

fn muted_at_end(frames: &[Option<Vec<f32>>], s: usize) -> bool {
    frames.iter().rev().flatten().next().unwrap()[s] == 0.0
}

// Conforming input, recovery and order.

/// The writer's own stream: channel status is recovered, every signal
/// plays after one good block in both sequences, within two blocks and a
/// packet at the worst start phase, PCM bit for bit, with no fallback and
/// nothing misaligned.
#[test]
fn the_writers_stream_plays_after_its_first_good_blocks() {
    for (fpp, start) in [
        (48usize, 48i64),
        (6, 6),
        (48, 0),
        (6, 192 - 6),
        (48, -500 * 48),
    ] {
        let ch = 6;
        let mut writer = Am824Writer::new(ch as u16, pcm_status());
        let mut rig = Rig::new(ch);
        let mut muted_frames = None;
        for p in 0..(1_000 / fpp) as i64 {
            let first = start + p * fpp as i64;
            let samples: Vec<f32> = (0..fpp * ch)
                .map(|i| sample_of(pcm_data(first + (i / ch) as i64, i % ch)))
                .collect();
            let mut payload = vec![0u8; fpp * ch * 4];
            writer.write(first, &samples, &mut payload);
            let mut out = vec![9.0; fpp * ch];
            rig.r.read(first as u32, &payload, &mut out);
            if muted_frames.is_none() && out[0] != 0.0 {
                muted_frames = Some(p as usize * fpp);
            }
            if muted_frames.is_some() {
                assert_eq!(out, samples, "bit for bit once playing");
            }
        }
        let muted = muted_frames.expect("plays");
        assert!(
            muted < 2 * BLOCK_FRAMES + fpp,
            "{fpp} from {start}: {muted}"
        );
        let c = rig.counts();
        assert_eq!((c.fallbacks, c.block_misaligned, c.crc_errors), (0, 0, 0));
        assert_eq!(
            (c.parity_errors, c.frame_misaligned, c.muted_pairs),
            (0, 0, 0)
        );
        for k in 0..3 {
            assert_eq!(rig.pair(k).reason, PairReason::Audio);
        }
        for s in 0..ch {
            let got = rig.status.read(s).unwrap();
            assert_eq!(got.status, pcm_status());
            assert_eq!(
                (got.crc_ok, got.own_block_start),
                (Some(true), s.is_multiple_of(2))
            );
        }
    }
}

/// At 1 ms, joining at a block's second packet is the worst phase: 144
/// frames to the first B, then the block.
#[test]
fn the_worst_start_phase_unmutes_without_a_fallback() {
    let g = Gen::conforming(2);
    let mut rig = Rig::new(2);
    let frames = rig.play(&g, 48, 48 + 20 * 48, 48, |_| false);
    let first = audible_from(&frames, &g, 48, 0).unwrap();
    assert!(first < 2 * BLOCK_FRAMES + 48, "{first}");
    assert!(first >= 144 + BLOCK_FRAMES, "{first}");
    assert_eq!(rig.counts().fallbacks, 0);
}

/// Duplicates, reordered, older and late packets of the same stream among
/// in-sequence ones change no state and no counter, and are decoded under
/// the current mute (an old stream's stragglers are silence: see
/// `read_stale`).
#[test]
fn packets_out_of_sequence_change_nothing_and_play_under_the_current_mute() {
    let g = Gen::conforming(2);
    let mut rig = Rig::new(2);
    let mut plain = Rig::new(2);
    let mut f = 0i64;
    for p in 0..30 {
        let a = rig.packet(&g, f, 48);
        let b = plain.packet(&g, f, 48);
        assert_eq!(a, b);
        // A duplicate, an older packet, a much older one.
        for back in [0i64, 48, 96 * 5] {
            if f - back < 0 {
                continue;
            }
            let out = rig.packet(&g, f - back, 48);
            if rig.pair(0).muted() {
                assert!(out.iter().all(|&s| s == 0.0), "packet {p}");
            } else {
                assert_eq!(out[0], sample_of(g.data(f - back, 0)), "packet {p}");
            }
        }
        assert_eq!(rig.counts(), plain.counts(), "packet {p}");
        assert_eq!(rig.pair(0).reason, plain.pair(0).reason);
        f += 48;
    }
    assert_eq!(rig.pair(0).reason, PairReason::Audio);
}

/// A gap drops partial blocks without counting them misaligned; the next
/// whole block plays.
#[test]
fn a_gap_drops_partial_blocks_without_counting_them_misaligned() {
    let g = Gen::conforming(2);
    let mut rig = Rig::new(2);
    let frames = rig.play(&g, 0, 48 * 60, 48, |f| f % (48 * 7) == 48 * 3);
    assert_eq!(rig.counts().block_misaligned, 0);
    assert!(audible_from(&frames, &g, 0, 0).is_some());
    assert_eq!(rig.pair(0).reason, PairReason::Audio);
}

#[test]
fn reset_mutes_again() {
    let g = Gen::conforming(2);
    let mut rig = Rig::new(2);
    rig.play(&g, 0, 48 * 20, 48, |_| false);
    assert!(!rig.pair(0).muted());
    let counts = rig.counts();
    rig.r.reset();
    assert_eq!(rig.pair(0).reason, PairReason::Waiting);
    assert_eq!(rig.counts().muted_pairs, 1);
    assert_eq!(rig.counts().blocks, counts.blocks, "counters kept");
    let out = rig.packet(&g, 48 * 20, 48);
    assert!(out.iter().all(|&s| s == 0.0));
    let frames = rig.play(&g, 48 * 21, 48 * 40, 48, |_| false);
    assert!(audible_from(&frames, &g, 48 * 21, 1).is_some());
}

// AES10-style input.

/// B on both subframes at independent phases, B with F = 0, and C not
/// aligned between them: each sequence follows its own B and reads its
/// own block.
#[test]
fn aes10_style_input_is_read_per_sequence() {
    let mut g = Gen::conforming(2);
    g.b_on = vec![true, true];
    g.b_shift = vec![0, 77];
    g.c_shift = vec![0, 77];
    let mut other = pcm_status().0;
    other[3] = 0x5a;
    g.status[1] = ChannelStatus(other).with_crc();
    let mut rig = Rig::new(2);
    let frames = rig.play(&g, 0, 48 * 30, 48, |_| false);
    assert!(audible_from(&frames, &g, 0, 1).is_some());
    assert_eq!(rig.status.read(0).unwrap().status, pcm_status());
    assert_eq!(rig.status.read(1).unwrap().status, g.status[1]);
    assert!(rig.status.read(1).unwrap().own_block_start);
    let c = rig.counts();
    assert_eq!((c.block_misaligned, c.crc_errors, c.fallbacks), (0, 0, 0));
    assert_eq!(rig.pair(0).reason, PairReason::Audio);
}

/// B on subframe 2 only: subframe 1 follows it, and the signal plays on
/// good blocks.
#[test]
fn b_on_subframe_2_only_is_followed_by_subframe_1() {
    let mut g = Gen::conforming(2);
    g.b_on = vec![false, true];
    let mut rig = Rig::new(2);
    let frames = rig.play(&g, 0, 48 * 30, 48, |_| false);
    assert!(audible_from(&frames, &g, 0, 0).is_some());
    assert_eq!(rig.pair(0).reason, PairReason::Audio);
    assert_eq!(rig.counts().fallbacks, 0);
}

/// B on subframe 2 only and subframe 1's C not aligned to it, so subframe
/// 1's "byte 0" is a window of its block with bit 1 set: not evidence. Its
/// blocks fail their CRCC, and the signal plays after 576 frames ("CRC
/// failing"). Once subframe 1's alignment produces a good block, its
/// later byte 0 is evidence.
#[test]
fn aes10_false_evidence_does_not_mute() {
    let mut g = Gen::conforming(2);
    g.b_on = vec![false, true];
    // Subframe 1's block starts 7 frames early: its "byte 0" window holds
    // block bits 7 to 14; bit 1 of the window is block bit 8, byte 1 bit 0.
    let mut bytes = pcm_status().0;
    bytes[1] = 0x01;
    g.status[0] = ChannelStatus(bytes).with_crc();
    g.c_shift = vec![-7, 0];
    let mut rig = Rig::new(2);
    let frames = rig.play(&g, 0, 48 * 30, 48, |_| false);
    let first = audible_from(&frames, &g, 0, 0).unwrap();
    assert!((FALLBACK_FRAMES as usize - 1..FALLBACK_FRAMES as usize + 48).contains(&first));
    assert_eq!(
        rig.pair(0).reason,
        PairReason::Fallback(FallbackReason::CrcFailing)
    );
    let c = rig.counts();
    assert_eq!(c.data_frames, 0);
    assert!(c.crc_errors > 0);

    // Now aligned, carrying data: the good block proves the alignment,
    // and after that its byte 0 is evidence.
    g.c_shift = vec![0, 0];
    g.status[0] = data_status();
    rig.play(&g, 48 * 30, 48 * 45, 48, |_| false);
    assert!(rig.pair(0).muted());
    assert_eq!(rig.pair(0).reason, PairReason::PartnerCarriesData);
}

// Data paired with PCM (the pinned limitation).

#[test]
fn the_pcm_partner_of_data_is_muted_with_it() {
    for bursts in [true, false] {
        let mut g = Gen::conforming(2);
        g.status[1] = data_status();
        if bursts {
            for n in 0..20 {
                g.subframe_burst(10 + n * 200, 1, 0x96_f872, 0xa5_4e1f, 2);
            }
        }
        let mut rig = Rig::new(2);
        let frames = rig.play(&g, 0, 48 * 60, 48, |_| false);
        assert!(muted_at_end(&frames, 0) && muted_at_end(&frames, 1));
        let state = rig.pair(0);
        assert_eq!(state.reason, PairReason::PartnerCarriesData);
        assert_eq!(state.data_sequence, Some(1));
        assert_eq!(state.subframe_mode, bursts, "bursts {bursts}");
        assert!(rig.counts().data_frames > 0);
    }
}

// Stray B.

/// One stray B on subframe 2: it follows its own B, then after 384 frames
/// follows subframe 1's again, with one misalignment counted, and good
/// blocks resume.
#[test]
fn a_stray_b_costs_at_most_two_blocks() {
    let mut g = Gen::conforming(2);
    g.stray_b = vec![(192 * 3 + 50, 1)];
    let mut rig = Rig::new(2);
    rig.play(&g, 0, 192 * 3, 48, |_| false);
    assert_eq!(rig.pair(0).reason, PairReason::Audio);
    let blocks = rig.status.read(1).unwrap().block;
    rig.play(&g, 192 * 3, 192 * 6, 48, |_| false);
    assert_eq!(rig.counts().block_misaligned, 1);
    rig.play(&g, 192 * 6, 192 * 9, 48, |_| false);
    assert_eq!(rig.counts().block_misaligned, 1);
    let latest = rig.status.read(1).unwrap();
    assert!(latest.block > blocks && !latest.own_block_start);
    assert_eq!(latest.crc_ok, Some(true));
    assert_eq!(rig.pair(0).reason, PairReason::Audio);
}

/// The same stray B while the signal is muted for data: when the data ends
/// and audio resumes, it plays.
#[test]
fn a_stray_b_while_muted_for_data_then_audio_resumes() {
    let mut g = Gen::conforming(2);
    g.status = vec![data_status(); 2];
    g.stray_b = vec![(192 * 3 + 50, 1)];
    let mut rig = Rig::new(2);
    rig.play(&g, 0, 192 * 6, 48, |_| false);
    assert_eq!(rig.pair(0).reason, PairReason::NonAudio);
    g.status = vec![pcm_status(); 2];
    let frames = rig.play(&g, 192 * 6, 192 * 12, 48, |_| false);
    assert!(!muted_at_end(&frames, 0));
    assert_eq!(rig.pair(0).reason, PairReason::Audio);
}

/// After the decay, subframe 2's alignment is not trusted until it proves
/// itself: a "byte 0" window with bit 1 set from a misaligned C is not
/// evidence.
#[test]
fn after_a_decay_subframe_2_is_not_trusted_until_a_good_block() {
    let mut g = Gen::conforming(2);
    g.stray_b = vec![(192 * 3 + 50, 1)];
    let mut rig = Rig::new(2);
    rig.play(&g, 0, 192 * 6, 48, |_| false);
    assert_eq!(rig.pair(0).reason, PairReason::Audio);
    // Subframe 2's C slips by 7 frames, with byte 1 bit 0 set: its window
    // reads bit 1 of "byte 0" set, and its CRCC fails.
    let mut bytes = pcm_status().0;
    bytes[1] = 0x01;
    g.status[1] = ChannelStatus(bytes).with_crc();
    g.c_shift = vec![0, -7];
    rig.play(&g, 192 * 6, 192 * 12, 48, |_| false);
    assert_eq!(rig.counts().data_frames, 0);
    assert!(!rig.pair(0).muted());
}

// An unpaired last sequence.

#[test]
fn an_unpaired_last_sequence_stands_alone() {
    // Three sequences: signal 1 is sequence 2 alone, which never shows B.
    let mut g = Gen::conforming(3);
    g.b_on = vec![true, false, false];
    let mut rig = Rig::new(3);
    let frames = rig.play(&g, 0, 48 * 20, 48, |_| false);
    assert_eq!(rig.pair(0).reason, PairReason::Audio);
    assert_eq!(
        rig.pair(1).reason,
        PairReason::Fallback(FallbackReason::NoBlockStart)
    );
    assert!(audible_from(&frames, &g, 0, 2).unwrap() >= FALLBACK_FRAMES as usize - 1);
    // With its own B and data: it mutes alone, and only by subframe mode.
    let mut g = Gen::conforming(3);
    g.status[2] = data_status();
    let mut rig = Rig::new(3);
    rig.play(&g, 0, 48 * 20, 48, |_| false);
    assert_eq!(rig.pair(0).reason, PairReason::Audio);
    assert_eq!(rig.pair(1).reason, PairReason::NonAudio);
    let mut g = Gen::conforming(3);
    g.subframe_burst(300, 2, 0x96_f872, 0xa5_4e1f, 2);
    let mut rig = Rig::new(3);
    rig.play(&g, 0, 48 * 20, 48, |_| false);
    assert_eq!(rig.pair(1).reason, PairReason::St337);
    assert_eq!(rig.pair(0).reason, PairReason::Audio);
}

// The bounded wait.

#[test]
fn the_fallback_names_its_reason() {
    // No B at all.
    let mut g = Gen::conforming(2);
    g.b_on = vec![false, false];
    let cases: Vec<(Gen, usize, i64, FallbackReason)> = vec![
        (g, 48, 0, FallbackReason::NoBlockStart),
        // B, but every 100 frames: always misaligned.
        (
            {
                let mut g = Gen::conforming(2);
                g.b_on = vec![false, false];
                g.stray_b = (0..20).map(|n| (n * 100, 0)).collect();
                g
            },
            48,
            0,
            FallbackReason::BlocksMisaligned,
        ),
        // Steady loss at 125 µs: 1 packet in 32, so no block completes.
        (Gen::conforming(2), 6, 32, FallbackReason::BlocksIncomplete),
        // Complete blocks whose CRCC fails.
        (
            {
                let mut g = Gen::conforming(2);
                g.status = vec![bad_crc(pcm_status()); 2];
                g
            },
            48,
            0,
            FallbackReason::CrcFailing,
        ),
    ];
    for (g, fpp, every, reason) in cases {
        let mut rig = Rig::new(2);
        let drop = |f: i64| every > 0 && (f / fpp as i64) % every == 5;
        let frames = rig.play(&g, 0, 1_200, fpp, drop);
        assert_eq!(
            rig.pair(0).reason,
            PairReason::Fallback(reason),
            "{reason:?}"
        );
        assert_eq!(rig.counts().fallbacks, 1);
        let first = audible_from(&frames, &g, 0, 0).unwrap();
        assert!(
            (FALLBACK_FRAMES as usize - fpp..FALLBACK_FRAMES as usize + fpp).contains(&first),
            "{reason:?}: {first}"
        );
        assert!(rig.pair(0).changed_at >= FALLBACK_FRAMES - 1);
    }
}

/// A signal whose block says "not PCM" stays muted past 576 frames: the
/// fallback never releases a mute while evidence stands.
#[test]
fn non_audio_is_never_released_by_the_fallback() {
    let mut g = Gen::conforming(2);
    g.status = vec![data_status(); 2];
    let mut rig = Rig::new(2);
    let frames = rig.play(&g, 0, 48 * 60, 48, |_| false);
    assert!(audible_from(&frames, &g, 0, 0).is_none());
    assert_eq!(rig.pair(0).reason, PairReason::NonAudio);
    assert_eq!(rig.counts().fallbacks, 0);
    // A block of data in one sequence mutes the signal.
    let mut g = Gen::conforming(2);
    g.status[0] = data_status();
    let mut rig = Rig::new(2);
    rig.play(&g, 0, 48 * 60, 48, |_| false);
    assert!(rig.pair(0).muted());
}

// Asymmetric trust (revision 6).

/// Data under steady loss (1 packet in 32 at 125 µs, so no block ever
/// completes) stays muted: each block's byte 0 still says "not PCM".
#[test]
fn lossy_data_stays_muted() {
    let mut g = Gen::conforming(2);
    g.status = vec![data_status(); 2];
    let mut rig = Rig::new(2);
    let frames = rig.play(&g, 0, 6 * 32 * 40, 6, |f| (f / 6) % 32 == 5);
    assert!(audible_from(&frames, &g, 0, 0).is_none());
    assert_eq!(rig.pair(0).reason, PairReason::NonAudioUnverified);
    assert_eq!(rig.counts().fallbacks, 0);
    assert_eq!(rig.counts().blocks, 0);
}

/// Data whose blocks all fail their CRCC: muted on the validity bits when
/// V = 1, and on byte 0 ("unverified") when V = 0; no block is ever good,
/// nor published as valid.
#[test]
fn data_with_a_bad_crcc_stays_muted() {
    for v in [true, false] {
        let mut g = Gen::conforming(2);
        g.status = vec![bad_crc(data_status()); 2];
        if v {
            g.v = |_, _| true;
        }
        let mut rig = Rig::new(2);
        let frames = rig.play(&g, 0, 48 * 60, 48, |_| false);
        assert!(audible_from(&frames, &g, 0, 0).is_none());
        let want = if v {
            PairReason::NonAudioValidity
        } else {
            PairReason::NonAudioUnverified
        };
        assert_eq!(rig.pair(0).reason, want);
        assert_eq!(rig.counts().fallbacks, 0);
        assert!(!rig.status.read(0).unwrap().valid());
    }
}

/// PCM whose CRCC fails plays after the start-up wait.
#[test]
fn pcm_with_a_bad_crcc_plays_after_the_wait() {
    let mut g = Gen::conforming(2);
    g.status = vec![bad_crc(pcm_status()); 2];
    let mut rig = Rig::new(2);
    let frames = rig.play(&g, 0, 48 * 30, 48, |_| false);
    assert!(audible_from(&frames, &g, 0, 0).unwrap() <= FALLBACK_FRAMES as usize);
    assert_eq!(
        rig.pair(0).reason,
        PairReason::Fallback(FallbackReason::CrcFailing)
    );
}

/// Data ends and PCM resumes with the CRCC still bad: released 576 frames
/// after the last byte 0 that said "not PCM".
#[test]
fn data_ending_under_a_bad_crcc_is_released_576_frames_after_the_last_non_audio_byte_0() {
    let mut g = Gen::conforming(2);
    g.status = vec![bad_crc(data_status()); 2];
    let mut rig = Rig::new(2);
    rig.play(&g, 0, 192 * 5, 48, |_| false);
    assert_eq!(rig.pair(0).reason, PairReason::NonAudioUnverified);
    // The last "not PCM" byte 0 was complete at frame 192 × 4 + 7.
    let last = 192 * 4 + 8;
    g.status = vec![bad_crc(pcm_status()); 2];
    let frames = rig.play(&g, 192 * 5, 192 * 12, 48, |_| false);
    let first = 192 * 5 + audible_from(&frames, &g, 192 * 5, 0).unwrap() as i64;
    assert!(
        (last + FALLBACK_FRAMES as i64 - 1..last + FALLBACK_FRAMES as i64 + 48).contains(&first),
        "{first}"
    );
}

/// The `am824_reader` fuzz crash 77c225ee (PR #94): an unconfirmed 16-bit
/// ST 337 match changes the published state (its flag) but is not
/// evidence, so it does not restart release (ii). Data whose byte 0 is
/// heard once and then lost to gaps is released 576 frames heard after
/// that byte 0, though the flag came later; here the release, its
/// fallback and a new "not PCM" byte 0 fall in one packet, which stays
/// silent and leaves the published state as it was.
#[test]
fn an_unconfirmed_st337_match_does_not_restart_release_ii() {
    let mut g = Gen::conforming(2);
    g.status = vec![data_status(); 2];
    // A 16-bit preamble in subframe 2, not after quiet words: unconfirmed.
    g.subframe_burst(300, 1, 0xf8_7200, 0x4e_1f00, 0);
    let mut rig = Rig::new(2);
    let mut out = Vec::new();
    // Block 0 to frame 144: byte 0 says "not PCM" at frame 7 (heard 7).
    out.extend(rig.play(&g, 0, 144, 48, |_| false).into_iter().flatten());
    let muted = rig.pair(0);
    assert_eq!(muted.reason, PairReason::NonAudioUnverified);
    assert!(!muted.unconfirmed_st337);
    // Then only frames 48 to 144 of blocks 1 to 4, and 48 to 96 of block
    // 5: no block start is heard, so no byte 0 either. 576 frames heard.
    for n in 1..=5 {
        let end = if n == 5 { 96 } else { 144 };
        let frames = rig.play(&g, n * B + 48, n * B + end, 48, |_| false);
        out.extend(frames.into_iter().flatten());
        if n == 1 {
            // The match at frame 300 sets the flag: a new published state.
            assert_eq!(rig.counts().st337_unconfirmed, 1);
            assert_eq!(rig.counts().st337_bursts, 0);
        }
    }
    let flagged = rig.pair(0);
    assert_eq!(flagged.reason, PairReason::NonAudioUnverified);
    assert!(flagged.unconfirmed_st337);
    assert_ne!(flagged, muted);
    assert_eq!(rig.counts().fallbacks, 0);
    // Frames 1122 to 1170: heard 583 at frame 1129 releases (ii) and falls
    // back (377 frames heard after the match's Pc at heard 206, 343 after
    // the packet that published the flag); block 6 starts at 1152 and its
    // byte 0 mutes again at 1159.
    let last = rig.packet(&g, 6 * B - 30, 48);
    assert_eq!(rig.counts().fallbacks, 1);
    assert_eq!(rig.pair(0), flagged);
    // Fails closed: not one sample of the stream was heard.
    out.extend(last.chunks(2).map(<[f32]>::to_vec));
    assert!(out.iter().flatten().all(|s| s.to_bits() == 0));
}

/// Byte 0 says "not PCM" in blocks 0 and 1 (complete at frames 7 and
/// 199); from frame 384, PCM whose CRCC fails, so no block is good and
/// release (i) cannot come. Returns each frame heard, to `to`.
fn stale_data_then_bad_pcm(rig: &mut Rig, g: &mut Gen, to: i64) -> Vec<Option<Vec<f32>>> {
    g.status = vec![bad_crc(data_status()); 2];
    let mut frames = rig.play(g, 0, 2 * B, 8, |_| false);
    assert_eq!(rig.pair(0).reason, PairReason::NonAudioUnverified);
    g.status = vec![bad_crc(pcm_status()); 2];
    frames.extend(rig.play(g, 2 * B, to, 8, |_| false));
    frames
}

/// Release (ii) counts its 576 frames from the last frame a hold stood, not
/// only from the last "not PCM" byte 0: under stale byte-0 evidence, a
/// validity hold that ends long after frame 199 + 576 keeps the signal
/// muted until 576 frames after its last frame, and it plays (a fallback)
/// then.
#[test]
fn release_ii_waits_576_frames_after_a_validity_hold_ends() {
    // V = 1 on frames 384 to 1343: the hold stands from frame 575 (192 in
    // a run) to 1534; frame 1535 ends the run of 192 V = 0 that clears it.
    let mut g = Gen::conforming(2);
    g.v = |f, _| (2 * B..7 * B).contains(&f);
    let mut rig = Rig::new(2);
    let mut frames = stale_data_then_bad_pcm(&mut rig, &mut g, 1_400);
    assert_eq!(rig.pair(0).reason, PairReason::NonAudioValidity);
    frames.extend(rig.play(&g, 1_400, 2_400, 8, |_| false));
    let due = 1_534 + FALLBACK_FRAMES as usize;
    let first = audible_from(&frames, &g, 0, 0).unwrap();
    // Released at frame `due`, heard from the next packet.
    assert!((due + 1..=due + 8).contains(&first), "{first}, due {due}");
    assert_eq!(
        rig.pair(0).reason,
        PairReason::Fallback(FallbackReason::CrcFailing)
    );
    assert_eq!(rig.counts().fallbacks, 1);
}

/// The same for an ST 337 hold: 576 frames after its last frame.
#[test]
fn release_ii_waits_576_frames_after_an_st337_hold_ends() {
    // A 24-bit burst whose Pc is frame 1002: the hold stands to frame
    // 1002 + 4095.
    let mut g = Gen::conforming(2);
    g.subframe_burst(1_000, 0, 0x96_f872, 0xa5_4e1f, 2);
    let mut rig = Rig::new(2);
    let frames = stale_data_then_bad_pcm(&mut rig, &mut g, 6_400);
    assert_eq!(rig.counts().st337_bursts, 1);
    let due = 1_002 + ST337_HOLD_FRAMES as usize - 1 + FALLBACK_FRAMES as usize;
    let first = audible_from(&frames, &g, 0, 0).unwrap();
    assert!((due + 1..=due + 8).contains(&first), "{first}, due {due}");
    assert_eq!(
        rig.pair(0).reason,
        PairReason::Fallback(FallbackReason::CrcFailing)
    );
    assert_eq!(rig.counts().fallbacks, 1);
}

/// A signal muted only by an ST 337 hold, with no block start (so no
/// channel status): the hold ends, the reason stays "ST 337", and 576
/// frames later release (ii) and the fallback come in one packet, with a
/// burst later in it muting again. The packet stays silent and the
/// published state is unchanged (the shape of the fuzz target's seed
/// `burst_after_release_in_fallback_packet`).
#[test]
fn a_burst_after_release_ii_in_the_fallback_packet() {
    let mut g = Gen::conforming(2);
    g.b_on = vec![false; 2];
    // Pc at frame 2: held to 2 + 4095 = 4097, released at 4673.
    g.subframe_burst(0, 0, 0x96_f872, 0xa5_4e1f, 2);
    // Pc at frame 4682, in the packet of frames 4672 to 4735.
    g.subframe_burst(4_680, 0, 0x96_f872, 0xa5_4e1f, 2);
    let mut rig = Rig::new(2);
    let mut frames = rig.play(&g, 0, 4_672, 64, |_| false);
    let held = rig.pair(0);
    assert_eq!(held.reason, PairReason::St337);
    assert_eq!(rig.counts().fallbacks, 0);
    assert_eq!(rig.counts().st337_bursts, 1);
    frames.extend(rig.play(&g, 4_672, 4_736, 64, |_| false));
    assert_eq!(rig.counts().fallbacks, 1);
    assert_eq!(rig.counts().st337_bursts, 2);
    assert_eq!(rig.pair(0), held);
    assert!(frames.iter().flatten().flatten().all(|s| s.to_bits() == 0));
}

/// PCM labelled audio with V = 1 throughout: good audio blocks do not lift
/// the validity hold, and the signal never flaps.
#[test]
fn a_good_audio_block_does_not_lift_a_validity_hold() {
    let mut g = Gen::conforming(2);
    g.v = |_, _| true;
    let mut rig = Rig::new(2);
    let mut reasons = Vec::new();
    for p in 0..60 {
        rig.packet(&g, p * 48, 48);
        reasons.push(rig.pair(0).reason);
    }
    reasons.dedup();
    assert_eq!(reasons, [PairReason::Waiting, PairReason::NonAudioValidity]);
}

/// 192 frames of V = 1 mute; 192 of V = 0 clear the hold, and the next good
/// audio block plays; isolated V = 1 only counts; under steady loss a V = 1
/// run still sets the hold. On one sequence alone, with the other playing
/// good audio blocks, the reason is the partner's.
#[test]
fn validity_bits() {
    let mut g = Gen::conforming(2);
    g.v = |f, _| (1_000..1_400).contains(&f);
    let mut rig = Rig::new(2);
    rig.play(&g, 0, 1_000 + 192, 8, |_| false);
    assert_eq!(rig.pair(0).reason, PairReason::NonAudioValidity);
    assert!(rig.pair(0).changed_at < 1_000 + 192 + 8);
    let frames = rig.play(&g, 1_192, 2_400, 8, |_| false);
    assert!(!muted_at_end(&frames, 0));
    assert_eq!(rig.pair(0).reason, PairReason::Audio);

    let mut g = Gen::conforming(2);
    g.v = |f, s| s == 1 && f % 50 == 0;
    let mut rig = Rig::new(2);
    rig.play(&g, 0, 2_000, 48, |_| false);
    assert_eq!(rig.pair(0).reason, PairReason::Audio);
    assert_eq!(rig.counts().invalid_samples, 2_016 / 50 + 1);

    let mut g = Gen::conforming(2);
    g.v = |_, _| true;
    let mut rig = Rig::new(2);
    rig.play(&g, 0, 6 * 32 * 20, 6, |f| (f / 6) % 32 == 5);
    assert_eq!(rig.pair(0).reason, PairReason::NonAudioValidity);

    let mut g = Gen::conforming(2);
    g.v = |f, s| s == 0 && f >= 1_000;
    let mut rig = Rig::new(2);
    rig.play(&g, 0, 1_400, 8, |_| false);
    let state = rig.pair(0);
    assert_eq!(state.reason, PairReason::PartnerCarriesData);
    assert_eq!((state.data_sequence, state.subframe_mode), (Some(0), false));
}

/// A forward timestamp jump while data evidence stands does not unmute.
#[test]
fn a_forward_jump_does_not_unmute() {
    let mut g = Gen::conforming(2);
    g.status = vec![data_status(); 2];
    let mut rig = Rig::new(2);
    rig.play(&g, 0, 192 * 3, 48, |_| false);
    assert!(rig.pair(0).muted());
    // Jump 10 s ahead, with the bursts' hold and byte 0 kept.
    let frames = rig.play(&g, 480_000, 480_000 + 96, 48, |_| false);
    assert!(muted_at_end(&frames, 0));
    assert!(rig.pair(0).muted());
}

// ST 337.

fn st337_rig(g: &Gen, frames: i64, fpp: usize) -> Rig {
    let mut rig = Rig::new(g.ch);
    rig.play(g, 0, frames, fpp, |_| false);
    rig
}

#[test]
fn st337_matches_mute_at_once_and_hold() {
    // Subframe mode, frame mode, and a subframe-mode preamble straddling
    // two packets (Pa in one, Pb and Pc in the next), each at 24 bits.
    let mut subframe = Gen::conforming(2);
    subframe.subframe_burst(1_008, 0, 0x96_f872, 0xa5_4e1f, 2);
    let mut frame = Gen::conforming(2);
    frame.frame_burst(1_008, 0, 0x96_f872, 0xa5_4e1f, 2);
    let mut straddle = Gen::conforming(2);
    straddle.subframe_burst(1_007, 1, 0x96_f872, 0xa5_4e1f, 2);
    // In one sequence (subframe mode) while the other plays good audio
    // blocks, the reason is the partner's.
    for (g, reason) in [
        (subframe, PairReason::PartnerCarriesData),
        (frame, PairReason::St337),
        (straddle, PairReason::PartnerCarriesData),
    ] {
        let mut rig = Rig::new(2);
        rig.play(&g, 0, 1_000, 8, |_| false);
        assert_eq!(rig.pair(0).reason, PairReason::Audio);
        rig.play(&g, 1_000, 1_008, 8, |_| false);
        assert_eq!(rig.counts().st337_bursts, 0, "not before Pc");
        rig.play(&g, 1_008, 1_016, 8, |_| false);
        assert!(rig.pair(0).muted());
        assert_eq!(rig.pair(0).reason, reason);
        assert_eq!(
            rig.pair(0).subframe_mode,
            reason == PairReason::PartnerCarriesData
        );
        assert_eq!(rig.counts().st337_bursts, 1);
        // Held 4096 frames after the match, then released.
        rig.play(&g, 1_016, 1_000 + 4_096 - 8, 8, |_| false);
        assert!(rig.pair(0).muted());
        let frames = rig.play(&g, 1_000 + 4_096 - 8, 6_400 + 576, 8, |_| false);
        assert!(!muted_at_end(&frames, 0));
    }
}

/// The 20-bit and 24-bit forms with each `data_mode`: the right one
/// mutes, the wrong one (or 3, reserved) does not.
#[test]
fn st337_data_mode_must_match_the_length_sent() {
    for (pa, pb, mode) in [
        (0x96_f872, 0xa5_4e1f, 2u8),
        (0x6f_8720, 0x54_e1f0, 1),
        (0x96_f870, 0xa5_4e10, 2), // 24-bit cut to 20
    ] {
        for pc_mode in 0..4u8 {
            let mut g = Gen::conforming(2);
            g.frame_burst(1_000, 0, pa, pb, pc_mode);
            let rig = st337_rig(&g, 1_200, 48);
            assert_eq!(
                rig.pair(0).muted(),
                pc_mode == mode,
                "{pa:#x} with data_mode {pc_mode}"
            );
        }
    }
}

/// 16-bit-class matches (native, and 24 or 20 cut to 16): one alone does
/// not mute but counts and flags; a second within 4096 frames, or an
/// extended sync before the first, mutes. Bits 4 to 7 set: no match. A
/// truncated form whose Pc names the truncated length: no match.
#[test]
fn st337_16_bit_matches_need_confirmation() {
    for (pa, pb, mode) in [
        (0xf8_7200u32, 0x4e_1f00u32, 0u8),
        (0x96_f800, 0xa5_4e00, 2),
        (0x6f_8700, 0x54_e100, 1),
    ] {
        // One alone.
        let mut g = Gen::conforming(2);
        g.subframe_burst(1_000, 0, pa, pb, mode);
        let rig = st337_rig(&g, 1_200, 48);
        assert_eq!(rig.pair(0).reason, PairReason::Audio, "{pa:#x}");
        assert!(rig.pair(0).unconfirmed_st337);
        assert_eq!(rig.counts().st337_unconfirmed, 1);
        assert_eq!(rig.counts().st337_bursts, 0);
        // The flag lapses after 4096 frames.
        let mut rig = rig;
        rig.play(&g, 1_200, 1_000 + 4_200, 48, |_| false);
        assert!(!rig.pair(0).unconfirmed_st337);

        // A second within 4096 frames.
        let mut g2 = g.clone();
        g2.subframe_burst(3_000, 0, pa, pb, mode);
        let rig = st337_rig(&g2, 3_100, 50);
        assert_eq!(
            rig.pair(0).reason,
            PairReason::PartnerCarriesData,
            "{pa:#x}"
        );
        assert_eq!(rig.counts().st337_bursts, 1);

        // A second after 4096 frames: unconfirmed again.
        let mut g3 = g.clone();
        g3.subframe_burst(5_200, 0, pa, pb, mode);
        let rig = st337_rig(&g3, 5_300, 50);
        assert!(!rig.pair(0).muted(), "{pa:#x}");
        assert_eq!(rig.counts().st337_unconfirmed, 2);

        // An extended sync: four quiet words before Pa.
        let mut g4 = g.clone();
        g4.quiet(1_000, 0, 4);
        let rig = st337_rig(&g4, 1_200, 48);
        assert_eq!(
            rig.pair(0).reason,
            PairReason::PartnerCarriesData,
            "{pa:#x}"
        );

        // Frame mode, its extended sync two frames of both subframes.
        let mut g5 = Gen::conforming(2);
        g5.frame_burst(1_000, 0, pa, pb, mode);
        g5.quiet(1_000, 0, 2);
        g5.quiet(1_000, 1, 2);
        let rig = st337_rig(&g5, 1_200, 48);
        assert_eq!(rig.pair(0).reason, PairReason::St337, "{pa:#x}");

        // Bits 4 to 7 set: no match at all.
        let mut g6 = Gen::conforming(2);
        g6.subframe_burst(1_000, 0, pa | 0x40, pb, mode);
        g6.quiet(1_000, 0, 4);
        let rig = st337_rig(&g6, 1_200, 48);
        assert_eq!(
            rig.counts().st337_unconfirmed + rig.counts().st337_bursts,
            0
        );
    }
    // A truncated form whose Pc names the truncated length.
    for (pa, pb, wrong) in [(0x96_f800u32, 0xa5_4e00u32, 0u8), (0x96_f870, 0xa5_4e10, 1)] {
        let mut g = Gen::conforming(2);
        g.subframe_burst(1_000, 0, pa, pb, wrong);
        g.quiet(1_000, 0, 4);
        let rig = st337_rig(&g, 1_200, 48);
        assert_eq!(
            rig.counts().st337_unconfirmed + rig.counts().st337_bursts,
            0
        );
    }
}

#[test]
fn a_gap_drops_the_st337_carry() {
    let mut g = Gen::conforming(2);
    // Pa at the last frame of a packet; the next packet is lost.
    g.subframe_burst(1_007, 0, 0x96_f872, 0xa5_4e1f, 2);
    g.data.insert((1_016, 0), 0xa5_4e1f);
    g.data.insert((1_017, 0), 2 << 13);
    let mut rig = Rig::new(2);
    rig.play(&g, 0, 1_200, 8, |f| f == 1_008);
    assert_eq!(rig.counts().st337_bursts, 0);
    assert!(!rig.pair(0).muted());
}

/// A preamble in a packet out of sequence refreshes a hold but never
/// starts one.
#[test]
fn an_out_of_sequence_match_refreshes_but_never_starts_a_hold() {
    let mut g = Gen::conforming(2);
    g.subframe_burst(2_010, 0, 0x96_f872, 0xa5_4e1f, 2);
    // The packet holding the burst (frames 1_968 to 2_015) comes late.
    let mut rig = Rig::new(2);
    rig.play(&g, 0, 1_968, 48, |_| false);
    rig.play(&g, 2_016, 4_000, 48, |_| false);
    assert!(!rig.pair(0).muted());
    rig.packet(&g, 1_968, 48);
    assert!(!rig.pair(0).muted(), "never starts a hold");
    assert_eq!(rig.counts().st337_bursts, 0);

    // With a hold standing from an earlier burst, the late packet's match
    // extends it.
    let mut g = Gen::conforming(2);
    g.subframe_burst(1_010, 0, 0x96_f872, 0xa5_4e1f, 2);
    g.subframe_burst(2_010, 0, 0x96_f872, 0xa5_4e1f, 2);
    let mut rig = Rig::new(2);
    rig.play(&g, 0, 1_968, 48, |_| false);
    rig.play(&g, 2_016, 1_010 + 4_096 - 48, 48, |_| false);
    rig.packet(&g, 1_968, 48);
    rig.play(&g, 1_010 + 4_096 - 48, 1_010 + 4_096 + 480, 48, |_| false);
    assert!(rig.pair(0).muted(), "the hold was extended");
}

/// Each mute change is published, and `muted_pairs` goes up and down.
#[test]
fn mute_changes_are_published_and_muted_pairs_moves_both_ways() {
    let mut g = Gen::conforming(4);
    g.frame_burst(2_000, 1, 0x96_f872, 0xa5_4e1f, 2);
    let mut rig = Rig::new(4);
    assert_eq!(rig.counts().muted_pairs, 2, "waiting from the start");
    rig.packet(&g, 0, 48);
    assert_eq!(rig.counts().muted_pairs, 2);
    rig.play(&g, 48, 1_968, 48, |_| false);
    assert_eq!(rig.counts().muted_pairs, 0);
    let before = rig.pair(1).changed_at;
    rig.play(&g, 1_968, 2_064, 48, |_| false);
    assert_eq!(rig.counts().muted_pairs, 1);
    assert_eq!(rig.pair(1).reason, PairReason::St337);
    assert!(rig.pair(1).changed_at > before);
    assert_eq!(rig.pair(0).reason, PairReason::Audio);
    rig.play(&g, 2_064, 2_000 + 4_096 + 600, 48, |_| false);
    assert_eq!(rig.counts().muted_pairs, 0);
}

/// A good audio block clears byte-0 evidence only, so a signal data-muted
/// by its block plays again once both sequences say PCM.
#[test]
fn data_then_pcm_with_good_blocks_plays_again() {
    let mut g = Gen::conforming(2);
    g.status = vec![data_status(); 2];
    let mut rig = Rig::new(2);
    rig.play(&g, 0, 192 * 4, 48, |_| false);
    assert_eq!(rig.pair(0).reason, PairReason::NonAudio);
    g.status = vec![pcm_status(); 2];
    let frames = rig.play(&g, 192 * 4, 192 * 7, 48, |_| false);
    let first = audible_from(&frames, &g, 192 * 4, 0).unwrap();
    assert!(first <= 2 * BLOCK_FRAMES, "{first}");
    assert_eq!(rig.pair(0).reason, PairReason::Audio);
}

/// Parity errors and F out of place are counted; the samples still play.
#[test]
fn parity_and_framing_errors_are_counted() {
    let g = Gen::conforming(2);
    let mut rig = Rig::new(2);
    rig.play(&g, 0, 48 * 20, 48, |_| false);
    let mut payload = g.payload(48 * 20, 48);
    payload[4 * 6] ^= 0x08; // P of frame 3, subframe 1
    payload[0] ^= 0x10; // F of the first word
    let mut out = vec![0.0; 96];
    rig.r.read(48 * 20, &payload, &mut out);
    assert_eq!(rig.counts().parity_errors, 1);
    assert_eq!(rig.counts().frame_misaligned, 1);
    assert_eq!(out[6], sample_of(g.data(48 * 20 + 3, 0)));
}

/// `read` allocates nothing once made, with a status reader polling on
/// another thread, for every kind of input above.
#[test]
fn read_allocates_nothing() {
    use crate::send_session::tests::counting::{COUNTING, EVENTS};
    use std::cell::Cell;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    let mut g = Gen::conforming(6);
    g.status[3] = bad_crc(data_status());
    g.b_on[5] = true;
    g.b_shift[5] = 31;
    g.v = |f, s| s == 4 && f % 3 == 0;
    for n in 0..10 {
        g.subframe_burst(500 + n * 900, 0, 0xf8_7200, 0x4e_1f00, 0);
        g.frame_burst(700 + n * 900, 1, 0x96_f872, 0xa5_4e1f, 2);
    }
    let payloads: Vec<(u32, Vec<u8>)> = (0..200i64)
        .map(|p| {
            // Some lost, some repeated, some late.
            let f = match p % 17 {
                3 => (p - 2) * 48,
                _ => p * 48,
            };
            (f as u32, g.payload(f, 48))
        })
        .filter(|(f, _)| f % (48 * 13) != 48 * 5)
        .collect();
    let mut rig = Rig::new(6);
    let reader = rig.status.clone();
    let stop = Arc::new(AtomicBool::new(false));
    let passes = Arc::new(AtomicU64::new(0));
    let poller = {
        let stop = stop.clone();
        let passes = passes.clone();
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                for s in 0..6 {
                    let _ = reader.try_read(s);
                }
                let _ = reader.pair(1);
                passes.fetch_add(1, Ordering::Relaxed);
            }
            passes.load(Ordering::Relaxed)
        })
    };
    // The poller may not have been scheduled yet; wait so it runs during the counted reads.
    while passes.load(Ordering::Relaxed) == 0 {
        std::thread::yield_now();
    }
    let mut out = vec![0f32; 48 * 6];
    let before = EVENTS.with(Cell::get);
    COUNTING.with(|c| c.set(true));
    for (n, (timestamp, payload)) in payloads.iter().enumerate() {
        rig.r.read(*timestamp, payload, &mut out);
        if n == 100 {
            rig.r.reset();
        }
    }
    COUNTING.with(|c| c.set(false));
    stop.store(true, Ordering::Relaxed);
    assert!(poller.join().unwrap() > 0);
    assert_eq!(EVENTS.with(Cell::get) - before, 0);
    let c = rig.counts();
    assert!(
        c.blocks > 0 && c.st337_bursts > 0 && c.invalid_samples > 0,
        "{c:?}"
    );
}

/// The ST 337 detector's false matches on PCM, measured: frames of loud
/// 16-bit-origin audio (low byte zero) and of 24-bit audio, through the
/// reader, counting confirmed and unconfirmed matches. Synthetic signals
/// (a band-limited random walk near full scale, and sines), not
/// recordings: a recording set can replace them. Slow in a debug build:
/// `cargo test -p anyway-stream --release --lib -- --ignored st337_false_matches --nocapture`.
#[test]
#[ignore = "a measurement: minutes of audio"]
fn st337_false_matches_on_pcm() {
    const SECONDS: i64 = 600;
    let frames = 48_000 * SECONDS;
    for (name, origin_16) in [("16-bit origin", true), ("24-bit", false)] {
        let mut rig = Rig::new(2);
        let mut writer = Am824Writer::new(2, pcm_status());
        let mut state = 0x2545_f491_4f6c_dd1du64;
        let mut walk = [0.0f64; 2];
        let mut samples = vec![0f32; 96];
        let mut payload = vec![0u8; 96 * 4];
        let mut out = vec![0f32; 96];
        let mut f = 0i64;
        while f < frames {
            for (i, sample) in samples.iter_mut().enumerate() {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                let step = (state >> 11) as f64 / (1u64 << 53) as f64 - 0.5;
                let c = i % 2;
                let t = (f + (i / 2) as i64) as f64 / 48_000.0;
                walk[c] = (walk[c] * 0.999 + step * 0.05).clamp(-0.6, 0.6);
                let mut v =
                    walk[c] + 0.35 * (t * 440.0 * (c + 1) as f64 * std::f64::consts::TAU).sin();
                if origin_16 {
                    v = (v * 32_768.0).round() / 32_768.0;
                }
                *sample = v as f32;
            }
            writer.write(f, &samples, &mut payload);
            rig.r.read(f as u32, &payload, &mut out);
            f += 48;
        }
        let c = rig.counts();
        println!(
            "{name}: {SECONDS} s at 48 kHz, 1 signal: {} confirmed, {} unconfirmed",
            c.st337_bursts, c.st337_unconfirmed
        );
    }
}

/// C-1: after a restart to lower timestamps, a straggler of the old stream
/// (far ahead of the new one) goes through `read_stale`: it changes no
/// state, so it neither starts the fallback nor re-times the reader, and
/// the new stream's ST 337 data that follows stays muted.
#[test]
fn an_old_stream_straggler_ahead_changes_nothing() {
    let old = Gen::conforming(2);
    let mut new = Gen::conforming(2);
    for n in 0..20 {
        new.frame_burst(10 + n * B, 0, 0x96_f872, 0xa5_4e1f, 2);
    }
    let mut rig = Rig::new(2);
    rig.play(&old, 100_000, 101_200, 48, |_| false);
    assert_eq!(rig.pair(0).reason, PairReason::Audio);
    // The restart: the receiver resets the reader.
    rig.r.reset();
    rig.play(&new, 0, 48, 48, |_| false);
    let before = (rig.counts(), rig.pair(0));
    // The straggler, 101,200 frames ahead of the new stream.
    let payload = old.payload(101_200, 48);
    let mut out = vec![9.0; 96];
    assert_eq!(rig.r.read_stale(&payload, &mut out), 96);
    assert!(out.iter().all(|s| s.to_bits() == 0), "silence");
    assert_eq!((rig.counts(), rig.pair(0)), before, "nothing changed");
    // The new stream goes on, in sequence, and its data stays muted.
    let frames = rig.play(&new, 48, 20 * B, 48, |_| false);
    assert!(
        frames.iter().flatten().all(|f| f.iter().all(|s| *s == 0.0)),
        "data reached the output"
    );
    assert_eq!(rig.counts().fallbacks, 0);
    assert!(rig.pair(0).muted());
}

/// An old-stream straggler is silence whatever the new stream's state:
/// the mute in force is the new stream's, so with the new stream playing
/// PCM an old packet of data would otherwise play. Nothing changes.
#[test]
fn an_old_stream_straggler_is_silence_while_the_new_stream_plays() {
    let new = Gen::conforming(2);
    let mut old = Gen::conforming(2);
    old.frame_burst(5, 0, 0x96_f872, 0xa5_4e1f, 2);
    let mut rig = Rig::new(2);
    rig.play(&new, 0, 1_200, 48, |_| false);
    assert_eq!(rig.pair(0).reason, PairReason::Audio);
    let before = (rig.counts(), rig.pair(0));
    let payload = old.payload(0, 48);
    let mut out = vec![9.0; 96];
    assert_eq!(rig.r.read_stale(&payload, &mut out), 96);
    assert!(out.iter().all(|s| s.to_bits() == 0), "{out:?}");
    assert_eq!((rig.counts(), rig.pair(0)), before, "nothing changed");
}
