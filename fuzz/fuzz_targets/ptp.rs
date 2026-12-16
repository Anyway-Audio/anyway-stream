// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! `paradiso_proto::ptp::parse`, with a round trip through `ptp::write`.

#![no_main]

use libfuzzer_sys::fuzz_target;
use paradiso_proto::ptp;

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
