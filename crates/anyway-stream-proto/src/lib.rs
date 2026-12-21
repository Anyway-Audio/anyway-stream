// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Wire formats used by AES67, with no I/O. Its one dependency is
//! `anyway-dns`, which holds the DNS messages.
//!
//! * [`rtp`]: the RTP fixed header (RFC 3550)
//! * [`pcm`]: L16, L20 and L24 linear PCM payloads (RFC 3551, RFC 3190), and Anyway Stream's 32-bit float
//! * [`am824`]: the SMPTE ST 2110-31 AM824 subframe layout (clause 5.4)
//! * [`sdp`]: session descriptions, with the AES67 clock attributes (RFC 4566, RFC 7273)
//! * [`fmtp`]: the SMPTE ST 2110 format-specific parameters of an audio stream
//!   (`channel-order`, `TSMODE`, `TSDELAY`, `MAXUDP`)
//! * [`sap`]: session announcements (RFC 2974)
//! * [`ptp`]: IEEE 1588-2008 (PTPv2) messages, and clock quality ([`ptp::quality`])
//! * [`dns`]: multicast DNS messages, for finding RAVENNA sessions (RFC 6762, RFC 6763);
//!   `anyway_dns::wire`, re-exported
//! * [`describe`]: serving a session description over HTTP and RTSP: requests and
//!   answers, no I/O
//! * [`rtsp`]: fetching a session description over RTSP (RFC 2326)
//! * [`ts_df`]: the time-stamped delay factor of a stream's arrivals (EBU Tech 3337)

#![deny(missing_docs)]
#![cfg_attr(not(test), no_std)]

#[macro_use]
extern crate alloc;
#[cfg(test)]
extern crate std;

/// The module moved to the crate `anyway-dns`; it is the same module,
/// so its types are the same types.
pub use anyway_dns::wire as dns;
pub mod am824;
pub mod describe;
pub mod fmtp;
pub mod pcm;
pub mod ptp;
pub mod rtp;
pub mod rtsp;
pub mod sap;
pub mod sdp;
pub mod ts_df;
pub use anyway_dns::text;

/// `f32::round` and `f64::round` (halves away from zero) for `no_std`,
/// where `core` has no float rounding on Rust 1.88 (this crate's minimum). A float at or
/// above 2^23 (2^52 for `f64`) is already whole, so it is returned as it
/// is (as is NaN and an infinity); below that the truncation to `i64` is
/// exact. The result equals `round`'s except that a zero result is always
/// `+0.0` (a test compares them; every caller casts or clamps the result).
pub(crate) fn round_f32(x: f32) -> f32 {
    if x.abs() >= 8_388_608.0 || x.is_nan() {
        return x;
    }
    let t = x as i64 as f32;
    let d = x - t;
    if d >= 0.5 {
        t + 1.0
    } else if d <= -0.5 {
        t - 1.0
    } else {
        t
    }
}

/// See [`round_f32`].
pub(crate) fn round_f64(x: f64) -> f64 {
    if x.abs() >= 4_503_599_627_370_496.0 || x.is_nan() {
        return x;
    }
    let t = x as i64 as f64;
    let d = x - t;
    if d >= 0.5 {
        t + 1.0
    } else if d <= -0.5 {
        t - 1.0
    } else {
        t
    }
}

#[cfg(test)]
mod round_tests {
    use super::{round_f32, round_f64};

    #[test]
    fn matches_std_round() {
        let mut vals = std::vec![
            0.0f64,
            -0.0,
            0.5,
            -0.5,
            1.5,
            -1.5,
            2.5,
            0.49999999999999994,
            8_388_607.5,
            4_503_599_627_370_497.0,
            1e30,
            -1e30
        ];
        let mut s = 0x2545F4914F6CDD1Du64;
        for _ in 0..100_000 {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            vals.push((s >> 11) as f64 / (1u64 << 53) as f64 * 2_000_000.0 - 1_000_000.0);
            vals.push(((s >> 40) as i64 - (1 << 23)) as f64 / 2.0);
        }
        for v in [f64::INFINITY, f64::NEG_INFINITY] {
            assert_eq!(round_f64(v), v);
            assert_eq!(round_f32(v as f32), v as f32);
        }
        assert!(round_f64(f64::NAN).is_nan() && round_f32(f32::NAN).is_nan());
        for v in vals {
            assert_eq!(round_f64(v), v.round(), "f64 {v}");
            assert_eq!(round_f32(v as f32), (v as f32).round(), "f32 {v}");
        }
    }
}
