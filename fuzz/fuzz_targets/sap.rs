// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! `anyway_stream_proto::sap::SapPacket::parse`, with a round trip through
//! `sap::write`.

#![no_main]

use anyway_stream_proto::sap::{self, SapPacket};
use libfuzzer_sys::fuzz_target;
use std::net::IpAddr;

fuzz_target!(|data: &[u8]| {
    let Ok(packet) = SapPacket::parse(data) else {
        return;
    };
    assert!(packet.payload.len() <= data.len());
    // `write` makes IPv4 packets with the SDP MIME type only.
    let IpAddr::V4(origin) = packet.origin else {
        return;
    };
    let bytes = sap::write(packet.deletion, packet.id_hash, origin, packet.payload);
    let again = SapPacket::parse(&bytes).expect("a written packet parses");
    assert_eq!(again.deletion, packet.deletion);
    assert_eq!(again.id_hash, packet.id_hash);
    assert_eq!(again.origin, packet.origin);
    assert_eq!(again.payload, packet.payload);
});
