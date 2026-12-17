// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! `paradiso_proto::pcm`: any encoding and channel count, and any payload,
//! through `Encoding::whole_frames` and `decode_f32_counted`, as a receiver
//! takes a packet. Never panics; the frames counted fit the payload; and no
//! NaN, infinity or subnormal comes out of F32, each one replaced being
//! counted.

#![no_main]

use libfuzzer_sys::fuzz_target;
use paradiso_proto::pcm::{decode_f32_counted, encode_f32_counted, Encoding};

const ENCODINGS: [Encoding; 4] = [Encoding::L16, Encoding::L24, Encoding::L20, Encoding::F32];

fuzz_target!(|data: &[u8]| {
    let [which, channels, payload @ ..] = data else {
        return;
    };
    let encoding = ENCODINGS[*which as usize % ENCODINGS.len()];
    // 1 to 64 channels, as a receiver may be described with.
    let channels = 1 + *channels as usize % 64;
    let Some(frames) = encoding.whole_frames(payload.len(), channels) else {
        return;
    };
    assert!(frames > 0);
    assert_eq!(encoding.payload_bytes(frames * channels), payload.len());

    let mut out = vec![0f32; frames * channels];
    let decoded = decode_f32_counted(encoding, payload, &mut out);
    assert_eq!(decoded.samples, out.len());
    if encoding == Encoding::F32 {
        assert!(out.iter().all(|s| s.is_finite() && !s.is_subnormal()));
        let replaced = payload
            .chunks_exact(4)
            .filter(|b| {
                let v = f32::from_be_bytes([b[0], b[1], b[2], b[3]]);
                !v.is_finite() || v.is_subnormal()
            })
            .count();
        assert_eq!(decoded.non_finite + decoded.subnormal, replaced);
    } else {
        assert_eq!((decoded.non_finite, decoded.subnormal), (0, 0));
        assert!(out.iter().all(|s| (-1.0..1.0).contains(s)));
    }

    // Encoded again, the payload comes back: bit for bit, except the
    // unused low four bits of a half-used L20 byte (written as zero) and
    // the F32 values replaced.
    let mut again = vec![0u8; payload.len()];
    let encoded = encode_f32_counted(encoding, &out, &mut again);
    assert_eq!(encoded.bytes, payload.len());
    assert_eq!((encoded.non_finite, encoded.subnormal), (0, 0));
    let mut back = vec![0f32; out.len()];
    decode_f32_counted(encoding, &again, &mut back);
    assert_eq!(
        back.iter().map(|s| s.to_bits()).collect::<Vec<_>>(),
        out.iter().map(|s| s.to_bits()).collect::<Vec<_>>()
    );
});
