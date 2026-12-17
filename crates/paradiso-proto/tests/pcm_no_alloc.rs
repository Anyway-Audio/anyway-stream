// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The sample conversions allocate nothing, for every encoding: they run on
//! the real-time send and receive paths.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use paradiso_proto::pcm::{
    decode_f32, decode_f32_counted, encode_f32, encode_f32_counted, Encoding,
};

// Counts the allocations made by the current thread.
struct Counting;

thread_local! {
    static COUNT: Cell<usize> = const { Cell::new(0) };
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = COUNT.try_with(|c| c.set(c.get() + 1));
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

#[test]
fn encoding_and_decoding_allocate_nothing() {
    // 1,440 bytes: the AES67 payload limit (AES67-2023 6.3).
    let mut samples = [0f32; 360];
    for (i, s) in samples.iter_mut().enumerate() {
        *s = match i % 6 {
            0 => f32::NAN,
            1 => f32::from_bits(1),
            2 => 2.0,
            _ => i as f32 / 360.0 - 0.5,
        };
    }
    let mut payload = [0u8; 1_440];
    let mut out = [0f32; 360];
    let mut total = 0;

    let before = COUNT.with(Cell::get);
    for encoding in [Encoding::L16, Encoding::L24, Encoding::L20, Encoding::F32] {
        let bytes = encode_f32(encoding, &samples, &mut payload);
        total += decode_f32(encoding, &payload[..bytes], &mut out);
        let encoded = encode_f32_counted(encoding, &samples, &mut payload);
        let decoded = decode_f32_counted(encoding, &payload[..encoded.bytes], &mut out);
        total += decoded.samples + encoded.non_finite + decoded.subnormal;
        total += encoding.payload_bytes(decoded.samples);
        total += encoding.whole_frames(encoded.bytes, 2).unwrap_or(0);
    }
    // F32 decode of patterns no encoder would write: a subnormal, a
    // signalling NaN and -infinity, each replaced and counted.
    let raw = [
        0x00, 0x00, 0x00, 0x01, 0x7f, 0xa0, 0x00, 0x00, 0xff, 0x80, 0x00, 0x00,
    ];
    let decoded = decode_f32_counted(Encoding::F32, &raw, &mut out);
    total += decode_f32(Encoding::F32, &raw, &mut out);
    assert_eq!(COUNT.with(Cell::get), before, "allocated while converting");
    assert_eq!(
        (decoded.samples, decoded.non_finite, decoded.subnormal),
        (3, 2, 1)
    );
    assert!(total > 0);
}
