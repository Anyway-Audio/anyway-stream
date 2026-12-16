// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Inputs the fuzz targets (fuzz/) found. See fuzz/README.md.

use paradiso_proto::dns::{Message, Name, Record, RecordData};
use paradiso_proto::sdp::Sdp;

const BASE: &str = "v=0\r\no=- 5 7 IN IP4 198.51.100.9\r\ns=x\r\nc=IN IP4 239.1.2.3/15\r\n\
    t=0 0\r\nm=audio 5004 RTP/AVP 98\r\na=rtpmap:98 L24/48000/8\r\n";

/// FOUND by the `sdp` target, NOT FIXED: a reference clock this crate does
/// not recognise, holding a backslash or a control character, is written
/// escaped (`RefClock`'s `Display` shows it as `\\` or `\u{1}`), so writing
/// and reading the description again gives other text. The escape is a deliberate
/// protection of terminals and logs, shared by `Display` and `to_sdp`;
/// writing it raw (or reading the escape back) is a design choice, not a
/// local fix, and `RefClock` is a frozen public type.
#[test]
#[ignore = "known: an unrecognised ts-refclk with a backslash or control character does not round-trip"]
fn a_refclock_with_a_backslash_or_control_character_round_trips() {
    for clock in ["x\u{1}y", "x\\y"] {
        let text = format!("{BASE}a=ts-refclk:{clock}\r\n");
        let stream = Sdp::parse(&text).unwrap().streams().remove(0);
        let again = Sdp::parse(&stream.to_sdp()).unwrap().streams();
        assert_eq!(again, vec![stream], "{clock:?}");
    }
}

/// FOUND by the `dns_wire` target, not a defect: the legacy `wire` module
/// writes a record of a type it does not handle (`RecordData::Other`) with
/// no data, as documented, and a reader refuses an AAAA with no data, so
/// the record is not there after a round trip. Pinned so that it is seen
/// if it changes; the target leaves such records out of its comparison.
#[test]
fn an_other_record_is_written_without_data_and_dropped_on_reading() {
    let message = Message {
        records: vec![Record {
            name: Name::new("host.example"),
            ttl: 1,
            cache_flush: false,
            data: RecordData::Other(28),
        }],
        ..Message::default()
    };
    let again = Message::parse(&message.write().unwrap()).unwrap();
    assert!(again.records.is_empty());
}
