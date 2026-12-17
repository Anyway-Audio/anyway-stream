// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! `paradiso::am824::Am824Reader`: arbitrary AM824 payloads at arbitrary
//! timestamps, with resets among them, as a receiver feeds it. Never
//! panics; every sample out is finite PCM in -1.0..1.0 (or silence); the
//! counters never go down (`muted_pairs`, a gauge, aside); and nothing is
//! allocated or freed by `read` or `reset` once the reader is made.

#![no_main]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::Arc;

use libfuzzer_sys::fuzz_target;
use paradiso::am824::{Am824Counts, Am824Reader, StatusBoard, StatusReader};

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

fuzz_target!(|data: &[u8]| {
    let [channels, rest @ ..] = data else {
        return;
    };
    // 1 to 8 subframe sequences, odd counts included (taken on receive).
    let channels = 1 + *channels as usize % 8;
    let board = Arc::new(StatusBoard::new(channels as u16));
    let status = StatusReader::new(board.clone());
    let mut reader = Am824Reader::new(channels as u16, board);
    let mut out = vec![0f32; 64 * channels];
    let mut timestamp = 0u32;
    let mut before = counters(&reader.counts());
    let mut rest = rest;
    // Records: a control byte, a timestamp step, then a payload of up to
    // 63 bytes.
    while let [control, step_high, step_low, tail @ ..] = rest {
        let len = (*control as usize & 0x3f).min(tail.len());
        let (payload, next) = tail.split_at(len);
        rest = next;
        let step = i16::from_be_bytes([*step_high, *step_low]);
        timestamp = timestamp.wrapping_add(step as i32 as u32);
        let mark = EVENTS.with(Cell::get);
        COUNTING.with(|c| c.set(true));
        if control & 0x40 != 0 {
            reader.reset();
        }
        let written = reader.read(timestamp, payload, &mut out);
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
        assert!(reader.counts().muted_pairs <= channels.div_ceil(2) as u64);
        for s in 0..channels {
            let _ = status.try_read(s);
        }
        for k in 0..status.pairs() {
            let _ = status.pair(k);
        }
    }
});
