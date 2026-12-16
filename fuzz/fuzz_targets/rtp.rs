// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! `paradiso_proto::rtp::RtpPacket::parse`, with a header round trip.

#![no_main]

use libfuzzer_sys::fuzz_target;
use paradiso_proto::rtp::{RtpPacket, HEADER_LEN};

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
