// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! `anyway_stream_proto::ptp::parse`, with a round trip through `ptp::write`.

#![no_main]

use anyway_stream_proto::ptp;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Ok((header, message)) = ptp::parse(data) else {
        return;
    };
    let _ = header.correction_ns();
    let _ = header.two_step();
    // A message of a type that is not read further has no writer.
    let Some(bytes) = ptp::write(&header, &message) else {
        return;
    };
    let (header_again, message_again) = ptp::parse(&bytes).expect("a written message parses");
    assert_eq!(message_again, message);
    assert_eq!(header_again, header);
});
