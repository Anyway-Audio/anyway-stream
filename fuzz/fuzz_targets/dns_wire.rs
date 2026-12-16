// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! `paradiso_dns::wire::Message::parse` (also `paradiso_proto::dns`), with
//! a round trip through `Message::write`.

#![no_main]

use libfuzzer_sys::fuzz_target;
use paradiso_dns::wire::{Message, RecordData};

fuzz_target!(|data: &[u8]| {
    let Ok((message, skipped)) = Message::parse_counting_skipped(data) else {
        return;
    };
    assert_eq!(Message::parse(data).as_ref(), Ok(&message));
    let _ = skipped;
    // A message with a name too long to write has no bytes.
    let Some(bytes) = message.write() else {
        return;
    };
    let mut again = Message::parse(&bytes).expect("a written message parses");
    // By design (see `RecordData::Other`) a record of a type this legacy
    // module does not handle is written with no data, which a reader then
    // refuses for the types it does handle (AAAA, say): those are not
    // compared. Everything else must come back the same.
    let mut message = message;
    for m in [&mut message, &mut again] {
        m.records
            .retain(|r| !matches!(r.data, RecordData::Other(_)));
    }
    assert_eq!(again, message);
});
