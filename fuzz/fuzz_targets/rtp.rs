// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! `anyway_stream_proto::rtp::RtpPacket::parse`, with a header round trip.

#![no_main]

use anyway_stream_proto::rtp::{RtpPacket, HEADER_LEN};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Ok(packet) = RtpPacket::parse(data) else {
        return;
    };
    // The payload is a slice of the input.
    assert!(packet.payload.len() <= data.len());
    // The fixed header written and read again is the same header.
    let mut out = [0u8; HEADER_LEN];
    packet.header.write(&mut out);
    let again = RtpPacket::parse(&out).expect("a written header parses");
    assert_eq!(again.header, packet.header);
});
