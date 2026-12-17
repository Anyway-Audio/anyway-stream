// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! `paradiso_dns::Message::parse`, the full codec, with a round trip
//! through `Message::write`.

#![no_main]

use libfuzzer_sys::fuzz_target;
use paradiso_dns::Message;

fuzz_target!(|data: &[u8]| {
    let Ok(mut message) = Message::parse(data) else {
        return;
    };
    // Records that could not be read are left out of what is written,
    // so they are not there to be counted again.
    message.skipped = 0;
    // A message read can always be written again (see `Message::parse`).
    let bytes = message.write().expect("a message read can be written");
    let again = Message::parse(&bytes).expect("a written message parses");
    assert_eq!(again, message);
});
