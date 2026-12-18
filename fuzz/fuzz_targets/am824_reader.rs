// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! `anyway_stream::am824::Am824Reader`: AM824 payloads at arbitrary
//! timestamps, with resets and stale packets among them, as a receiver
//! feeds it. A payload is either raw bytes or synthesised from a few bytes:
//! conforming AES3 (whole 192-frame blocks carrying PCM, data or consumer
//! channel status) with ST 337 bursts, validity bits, lost block starts
//! and bad parity mixed in, so that blocks and preambles span packets.
//!
//! Never panics; every sample out is finite PCM in -1.0..1.0 (or
//! silence); the counters never go down (`muted_pairs`, a gauge, aside);
//! nothing is allocated or freed by `read`, `read_stale` or `reset` once
//! the reader is made. And it fails closed: every sample of a signal
//! muted before or after a packet, and every sample of a stale packet, is
//! exactly +0.0; a packet behind or stale changes no state and counts no
//! fallback; and a fallback while a signal stays muted for data comes
//! only after 576 frames heard since that mute began, a confirmed ST 337
//! match, or a hold starting or ending (release (ii)).

#![no_main]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::Arc;

use anyway_stream::am824::{
    Am824Counts, Am824Reader, Am824Writer, ChannelStatus, PairReason, PairState, StatusBoard,
    StatusReader, FALLBACK_FRAMES,
};
use anyway_stream::proto::am824::Subframe;
use libfuzzer_sys::fuzz_target;

thread_local! {
    static COUNTING: Cell<bool> = const { Cell::new(false) };
    static EVENTS: Cell<usize> = const { Cell::new(0) };
}

struct Counting;

fn count() {
    if COUNTING.try_with(Cell::get).unwrap_or(false) {
        let _ = EVENTS.try_with(|c| c.set(c.get() + 1));
    }
}

// SAFETY: every call is passed on to the system allocator unchanged.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count();
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        count();
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        count();
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn counters(c: &Am824Counts) -> [u64; 10] {
    [
        c.blocks,
        c.block_misaligned,
        c.frame_misaligned,
        c.parity_errors,
        c.invalid_samples,
        c.crc_errors,
        c.data_frames,
        c.st337_bursts,
        c.st337_unconfirmed,
        c.fallbacks,
    ]
}

/// Whether a published reason is one of data.
fn data_reason(state: &PairState) -> bool {
    matches!(
        state.reason,
        PairReason::NonAudio
            | PairReason::NonAudioUnverified
            | PairReason::NonAudioValidity
            | PairReason::St337
            | PairReason::PartnerCarriesData
    )
}

/// Sets a word's DATA24, its parity kept right.
fn set_data(word: &mut [u8; 4], data: u32) {
    let mut w = Subframe::from_bytes(*word);
    w.data = data & 0xff_ffff;
    w.parity = (w.data.count_ones()
        + u32::from(w.validity)
        + u32::from(w.user)
        + u32::from(w.channel_status))
        % 2
        == 1;
    *word = w.to_bytes();
}

/// ST 337 preambles (Pa, Pb) in the forms the reader knows, with their
/// data modes.
const PREAMBLES: [(u32, u32, u32); 4] = [
    (0x96_f872, 0xa5_4e1f, 2),
    (0x6f_8720, 0x54_e1f0, 1),
    (0xf8_7200, 0x4e_1f00, 0),
    // 24-bit cut to 16: Pc gives the length sent, 24 bits.
    (0x96_f800, 0xa5_4e00, 2),
];

fuzz_target!(|data: &[u8]| {
    let [channels, rest @ ..] = data else {
        return;
    };
    // 1 to 8 subframe sequences, odd counts included (taken on receive).
    let channels = 1 + *channels as usize % 8;
    let board = Arc::new(StatusBoard::new(channels as u16));
    let status = StatusReader::new(board.clone());
    let mut reader = Am824Reader::new(channels as u16, board);
    let pairs = status.pairs();
    let mut out = vec![0f32; 64 * channels];
    // Writers for synthesised payloads (whole AES3 signals only).
    let pcm = ChannelStatus::professional_pcm(48_000).unwrap();
    let mut non_audio = pcm.0;
    non_audio[0] |= 0x02;
    let mut consumer = [0u8; 24];
    consumer[0] = 0x04;
    let even = channels & !1;
    let mut writers: Vec<Am824Writer> = if even > 0 {
        [
            pcm,
            ChannelStatus(non_audio).with_crc(),
            ChannelStatus(consumer),
        ]
        .into_iter()
        .map(|status| Am824Writer::new(even as u16, status))
        .collect()
    } else {
        Vec::new()
    };
    let samples: Vec<f32> = (0..64 * even)
        .map(|i| ((i * 7919) % 2000) as f32 / 4000.0 - 0.25)
        .collect();
    let mut synth = vec![0u8; 64 * channels * 4];
    let mut timestamp = 0u32;
    let mut expected: Option<u32> = None;
    let mut heard_in_mute = 0u64;
    let mut before = counters(&reader.counts());
    let mut rest = rest;
    // Records: a control byte, a timestamp step (two bytes, signed), a
    // frame count, then for a raw payload that many frames' bytes, or for
    // a synthesised one two bytes saying what to put in it.
    while let [control, step_high, step_low, frames, tail @ ..] = rest {
        let step = i16::from_be_bytes([*step_high, *step_low]);
        timestamp = timestamp.wrapping_add(step as i32 as u32);
        let frames = 1 + *frames as usize % 64;
        let payload: &[u8] = if control & 0x80 != 0 && even > 0 {
            let [kind, burst, next @ ..] = tail else {
                return;
            };
            rest = next;
            let words = synth.as_mut_slice();
            let writer = &mut writers[*kind as usize % 3];
            let bytes = writer.write(
                i64::from(timestamp),
                &samples[..frames * even],
                &mut words[..frames * even * 4],
            );
            // Re-spread to the stream's channels: the odd last one, if
            // any, carries a copy of the one before it.
            let used = frames * channels * 4;
            if channels != even {
                for f in (0..frames).rev() {
                    let from = f * even * 4;
                    let to = f * channels * 4;
                    words.copy_within(from..from + even * 4, to);
                    words.copy_within(to + (even - 1) * 4..to + even * 4, to + even * 4);
                }
            }
            debug_assert_eq!(bytes, frames * even * 4);
            let words = &mut words.as_chunks_mut::<4>().0[..frames * channels];
            // A burst: Pa and Pb, then Pc, in frame mode (signal
            // `burst & 3`) or subframe mode (sequence), from frame
            // `burst >> 3`, possibly past the packet's end (cut).
            if kind & 0x04 != 0 {
                let (pa, pb, mode) = PREAMBLES[(*kind as usize >> 4) % 4];
                let pc = mode << 13 | 0x1f;
                let at = (*burst as usize >> 3) % frames;
                let s = (*burst as usize & 7) % channels;
                if kind & 0x08 != 0 && s + 1 < channels && s % 2 == 0 {
                    set_data(&mut words[at * channels + s], pa);
                    set_data(&mut words[at * channels + s + 1], pb);
                    if at + 1 < frames {
                        set_data(&mut words[(at + 1) * channels + s], pc);
                    }
                } else {
                    for (i, d) in [pa, pb, pc].into_iter().enumerate() {
                        if at + i < frames {
                            set_data(&mut words[(at + i) * channels + s], d);
                        }
                    }
                }
            }
            // Validity bits, lost block starts, bad parity.
            for (i, word) in words.iter_mut().enumerate() {
                let mut w = Subframe::from_bytes(*word);
                if kind & 0x40 != 0 && i % channels == 0 {
                    w.validity = !w.validity;
                    w.parity = !w.parity;
                }
                if kind & 0x80 != 0 {
                    w.block_start = false;
                }
                if control & 0x10 != 0 && i == 0 {
                    w.parity = !w.parity;
                }
                *word = w.to_bytes();
            }
            &synth[..used]
        } else {
            let len = (frames * channels * 4).min(tail.len());
            let (payload, next) = tail.split_at(len);
            rest = next;
            payload
        };
        let mark = EVENTS.with(Cell::get);
        COUNTING.with(|c| c.set(true));
        if control & 0x40 != 0 {
            reader.reset();
            expected = None;
        }
        COUNTING.with(|c| c.set(false));
        let states_before: Vec<PairState> = (0..pairs).map(|k| status.pair(k)).collect();
        let fallbacks_before = reader.counts().fallbacks;
        let bursts_before = reader.counts().st337_bursts;
        COUNTING.with(|c| c.set(true));
        let stale = control & 0x20 != 0;
        let frames_in = (payload.len() / (4 * channels)).min(64) as u32;
        let behind = !stale
            && frames_in > 0
            && expected.is_some_and(|e| (timestamp.wrapping_sub(e) as i32) < 0);
        if !stale && !behind && frames_in > 0 {
            expected = Some(timestamp.wrapping_add(frames_in));
        }
        let written = if stale {
            reader.read_stale(payload, &mut out)
        } else {
            reader.read(timestamp, payload, &mut out)
        };
        COUNTING.with(|c| c.set(false));
        assert_eq!(EVENTS.with(Cell::get), mark, "read or reset allocated");
        assert_eq!(written, (payload.len() / (4 * channels)) * channels);
        assert!(out[..written]
            .iter()
            .all(|s| s.is_finite() && (-1.0..1.0).contains(s)));
        let now = counters(&reader.counts());
        assert!(
            now.iter().zip(before).all(|(n, b)| *n >= b),
            "{before:?} -> {now:?}"
        );
        before = now;
        assert!(reader.counts().muted_pairs <= pairs as u64);
        // Fails closed.
        let states_after: Vec<PairState> = (0..pairs).map(|k| status.pair(k)).collect();
        // Frames heard since signal 0's data mute began, a confirmed ST 337
        // match came, or its data reason changed in a way that only
        // evidence makes: a hold starting or ending (its last frame at
        // most one before this packet), or a block verifying data. Not
        // since any change of its state: a change need not be evidence (an
        // unconfirmed match's flag; a partner's good audio block making the
        // reason the partner's, or turning "non-audio" to "unverified"),
        // and release (ii) counts from evidence only.
        let (rb, ra) = (states_before[0].reason, states_after[0].reason);
        let in_mute = data_reason(&states_before[0]) && data_reason(&states_after[0]);
        let evidence_change = rb != ra
            && rb != PairReason::PartnerCarriesData
            && ra != PairReason::PartnerCarriesData
            && !(rb == PairReason::NonAudio && ra == PairReason::NonAudioUnverified);
        // The count before this packet's restarts, for the fallback check.
        let heard_prev = heard_in_mute;
        if !in_mute || evidence_change || reader.counts().st337_bursts > bursts_before {
            heard_in_mute = 0;
        } else if !stale && !behind {
            heard_in_mute += u64::from(frames_in);
        }
        for (at, sample) in out[..written].iter().enumerate() {
            let k = at % channels / 2;
            if states_after[k].muted() || (!stale && states_before[k].muted()) {
                assert_eq!(
                    sample.to_bits(),
                    0,
                    "signal {k} muted ({:?} -> {:?}) but sample {at} is {sample}",
                    states_before[k],
                    states_after[k]
                );
            }
            if stale {
                assert_eq!(sample.to_bits(), 0, "a stale packet is silence");
            }
        }
        // A packet behind the stream (or a stale one) changes no state
        // and counts no fallback: it decodes under the mute it finds.
        if stale || behind {
            assert_eq!(states_after, states_before, "a packet behind changed state");
            assert_eq!(
                reader.counts().fallbacks,
                fallbacks_before,
                "a fallback on a packet behind"
            );
        }
        // While a signal's published state is a data reason throughout, a
        // fallback counted for it must come from release (ii): it had
        // been data-muted for 576 frames heard since its last evidence,
        // which came no earlier than the last packet that restarted the
        // count: the one its mute began in, one with a confirmed ST 337
        // match, or one whose reason changed by evidence (a hold starting
        // or ending, a block verifying data). (Release and a new mute in
        // one packet leave the published state as it was.)
        //
        // Checked against the count from before this packet's restarts,
        // plus this packet: evidence in the fallback's own packet came
        // after the release (evidence before it would have stood in the
        // way of 576 quiet frames), so it cannot bound the release. A
        // confirmed burst that re-mutes after the release would otherwise
        // zero the count and report a correct release as early.
        if pairs == 1 && reader.counts().fallbacks > fallbacks_before {
            let (b, a) = (&states_before[0], &states_after[0]);
            if data_reason(b) && a == b {
                let heard = heard_prev + u64::from(frames_in);
                assert!(
                    // (Up to a packet, 64 frames, of the evidence's own
                    // packet came after it, before the state was seen; a
                    // hold's last frame may be the one before that packet.)
                    heard + 64 >= FALLBACK_FRAMES as u64,
                    "a fallback while muted for data: {b:?}, {heard} frames heard"
                );
            }
        }
        for s in 0..channels {
            let _ = status.try_read(s);
        }
    }
});
