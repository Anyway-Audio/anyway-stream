// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Two `OrdinaryClock`s, one that follows two clocks by address and one
//! that serves two by address, each handed any messages from any addresses
//! at any times. The first byte of a record says what comes: a message as
//! it stands, or one made well formed around the bytes, so that grants,
//! cancels and time under them are reached too.

#![no_main]

use std::net::{IpAddr, Ipv4Addr};

use anyway_stream::clock::ClockModel;
use anyway_stream::ordinary_clock::{ClockConfig, OrdinaryClock, Role, Transmit};
use anyway_stream::ptp_unicast::{UnicastClients, UnicastTable, MAX_CLIENTS};
use anyway_stream_proto::ptp::{self, signaling, ClockIdentity, Header, Message, PortIdentity};
use libfuzzer_sys::fuzz_target;

const GIVEN: [Ipv4Addr; 2] = [Ipv4Addr::new(192, 0, 2, 1), Ipv4Addr::new(198, 51, 100, 2)];

fn port(last: u8) -> PortIdentity {
    PortIdentity {
        clock: ClockIdentity([0x02, 0, 0, 0xff, 0xfe, 0, 0, last]),
        port: 1,
    }
}

/// Everything sent parses and goes to an address given, or, from the
/// clock that also leads the groups, to no address.
fn check(sent: &[Transmit], groups: bool) {
    for transmit in sent {
        ptp::parse(&transmit.bytes).expect("what is sent parses");
        match transmit.to {
            Some(to) => {
                let IpAddr::V4(ip) = to.ip() else {
                    panic!("IPv6")
                };
                assert!(GIVEN.contains(&ip), "sent to {ip}");
                assert_ne!(transmit.bytes[6] & 0x04, 0, "the unicast flag");
            }
            None => assert!(groups, "sent to a group"),
        }
    }
}

/// A message of the kind `what` names, with `body` for its content.
fn made(what: u8, from: u8, body: &[u8]) -> Option<Vec<u8>> {
    let kinds = [
        ptp::SIGNALING,
        ptp::ANNOUNCE,
        ptp::SYNC,
        ptp::FOLLOW_UP,
        ptp::DELAY_RESP,
        ptp::DELAY_REQ,
        ptp::MANAGEMENT,
    ];
    let kind = kinds[usize::from(what) % kinds.len()];
    let length = ptp::HEADER_LEN + body.len();
    let header = Header {
        message_type: kind,
        domain: 0,
        flags: ptp::FLAG_UNICAST,
        correction: 0,
        source: port(from),
        sequence_id: u16::from(body.first().copied().unwrap_or(0)),
        log_interval: 0x7f,
    };
    let mut bytes = ptp::write(&header, &Message::Sync { origin_ns: 0 })?;
    bytes.truncate(ptp::HEADER_LEN);
    bytes.extend_from_slice(body);
    bytes[0] = kind;
    bytes[2..4].copy_from_slice(&u16::try_from(length).ok()?.to_be_bytes());
    Some(bytes)
}

fuzz_target!(|data: &[u8]| {
    let given = GIVEN.map(IpAddr::V4);
    let mut following = ClockConfig::follow_only(0, port(9));
    following.unicast_masters = UnicastTable::new(&given).unwrap();
    let mut serving = ClockConfig::preferred(0, port(8), 100, 128);
    serving.unicast_serve = true;
    serving.unicast_clients = UnicastClients::new(&given).unwrap();
    let mut follower = OrdinaryClock::new(following, ClockModel::fixed(0, 0));
    let mut server = OrdinaryClock::new(serving, ClockModel::fixed(0, 1_000_000_000_000));
    server.poll(0);
    let mut now = 20_000_000_000i64;
    let mut left = data;
    while let [what, who, wait, length, rest @ ..] = left {
        let (body, rest) = rest.split_at(rest.len().min(usize::from(*length)));
        left = rest;
        now += i64::from(*wait) * i64::from(*wait) * 1_000_000;
        let from = match who & 3 {
            0 | 1 => GIVEN[usize::from(who & 1)],
            2 => Ipv4Addr::new(203, 0, 113, *who),
            _ => Ipv4Addr::from(u32::from(*who) << 24 | 0xff),
        };
        for (clock, groups) in [(&mut follower, false), (&mut server, true)] {
            let mut sent = clock.poll(now);
            let message = if what & 0x80 == 0 {
                Some(body.to_vec())
            } else {
                made(what & 0x7f, who >> 2 & 3, body)
            };
            if let Some(message) = message {
                let replies = clock.handle_message_from(&message, now, Some(from));
                if signaling::parse(&message).is_ok() {
                    assert!(replies.len() <= 1, "one answer to a message");
                    let longest = message.len().max(54) * 2;
                    assert!(replies.iter().all(|r| r.bytes.len() <= longest));
                }
                sent.extend(replies);
            }
            check(&sent, groups);
            for transmit in sent {
                if let Some(report) = transmit.report {
                    check(&clock.sent(report, now), groups);
                }
            }
        }
        let serving = server.unicast_serving(now).expect("it serves");
        assert!(serving.clients <= 4.min(MAX_CLIENTS));
        assert!(server.status().role == Role::Master || serving.clients <= 4);
        assert!(follower.unicast_status(now).is_some());
        assert_ne!(follower.status().role, Role::Master);
    }
    check(&follower.leave(now), false);
    check(&server.leave(now), true);
});
