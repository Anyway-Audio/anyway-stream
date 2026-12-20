// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! `anyway_stream_proto::ptp::management::parse`, with a round trip
//! through `management::write`, the data-field readers on whatever data
//! the TLV carries, and `OrdinaryClock::handle_message`, whose answer to a
//! management message must itself be a management message: a RESPONSE or
//! ACKNOWLEDGE to the same sequenceId.

#![no_main]

use anyway_stream::clock::ClockModel;
use anyway_stream::ordinary_clock::{ClockConfig, OrdinaryClock};
use anyway_stream_proto::ptp::management::{self, action, Tlv};
use anyway_stream_proto::ptp::{ClockIdentity, PortIdentity};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok(message) = management::parse(data) {
        if let Tlv::Management { data: field, .. } = message.tlv {
            let _ = management::DefaultDs::parse(field);
            let _ = management::CurrentDs::parse(field);
            let _ = management::ParentDs::parse(field);
            let _ = management::TimePropertiesDs::parse(field);
            let _ = management::PortDs::parse(field);
            let _ = management::parse_clock_description(field);
        }
        // Written, read again and written again, it is the same: a write
        // only pads an odd field and fixes the type and interval.
        if let Some(bytes) = management::write(&message) {
            let again = management::parse(&bytes).expect("a written message parses");
            assert_eq!(again.target, message.target);
            assert_eq!(again.action, message.action);
            assert_eq!(again.header.sequence_id, message.header.sequence_id);
            assert_eq!(management::write(&again).as_deref(), Some(&bytes[..]));
        }
    }

    let identity = PortIdentity {
        clock: ClockIdentity([0x02, 0, 0, 0xff, 0xfe, 0, 0, 1]),
        port: 1,
    };
    let mut clock = OrdinaryClock::new(
        ClockConfig::follow_only(data.get(4).copied().unwrap_or(0), identity),
        ClockModel::fixed(0, 0),
    );
    for reply in clock.handle_message(data, 0) {
        let answer = management::parse(&reply.bytes).expect("an answer parses");
        let asked = management::parse(data).expect("only a management message is answered");
        assert!(matches!(
            answer.action,
            action::RESPONSE | action::ACKNOWLEDGE
        ));
        assert_eq!(answer.header.sequence_id, asked.header.sequence_id);
        assert_eq!(answer.target, asked.header.source);
    }
});
