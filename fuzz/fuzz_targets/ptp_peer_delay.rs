// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! `anyway_stream::ordinary_clock::OrdinaryClock` on a P2P port (the peer
//! delay mechanism, IEEE 1588-2019 11.4) fed arbitrary messages at
//! arbitrary times, polled between them, and told of every departure it
//! asks to hear of: Pdelay_Req, Pdelay_Resp and Pdelay_Resp_Follow_Up from
//! any number of ports, in any order, late, repeated or forged, with
//! Syncs and Announces among them. Never panics; whatever it sends parses;
//! a link delay it gives is within the bounds it takes (-1 ms to 10 ms)
//! and never negative; a neighbor rate ratio within 0.1 % of 1; it never
//! sends a Delay_Req, and answers at most one Pdelay_Req a message.
//! Half the inputs run under IEEE 1588's P2P default profile with its
//! port intervals drawn, out of range ones included.

#![no_main]

use anyway_stream::clock::ClockModel;
use anyway_stream::ordinary_clock::{ClockConfig, DelayMechanism, OrdinaryClock};
use anyway_stream::proto::ptp::{self, ClockIdentity, PortIdentity};
use libfuzzer_sys::fuzz_target;

const DOMAIN: u8 = 110;

fuzz_target!(|data: &[u8]| {
    let [mode, rest @ ..] = data else {
        return;
    };
    let identity = PortIdentity {
        clock: ClockIdentity([0x02, 0, 0, 0xff, 0xfe, 0, 0, 1]),
        port: 1,
    };
    let mut config = if mode & 1 == 0 {
        ClockConfig::follow_only(DOMAIN, identity)
    } else {
        ClockConfig::preferred(DOMAIN, identity, 100, 128)
    };
    config.delay_mechanism = Some(DelayMechanism::P2P);
    config.log_min_pdelay_req_interval = Some(((mode >> 1) % 6) as i8);
    // Under IEEE 1588's P2P default profile, with its port values drawn
    // (out of range ones included: the clock holds them to their ranges).
    if mode & 0x80 != 0 {
        config.profile = anyway_stream::ptp_service::PtpProfile::Ieee1588P2P;
        config.intervals.log_announce_interval = Some((mode >> 4) as i8 % 7 - 1);
        config.intervals.log_sync_interval = Some((mode >> 2) as i8 % 5 - 2);
        config.intervals.announce_receipt_timeout = Some(mode % 13);
    }
    let mut clock = OrdinaryClock::new(config, ClockModel::fixed(0, 1_000_000_000_000));
    let mut now: i64 = 0;
    let mut rest = rest;
    // Records: a time step (two bytes, in 100 µs), a length, then that
    // many bytes of a message; the step's top bit set, the departures of
    // what goes are told 50 µs after it.
    while let [s0, s1, length, tail @ ..] = rest {
        let length = (*length as usize).min(tail.len());
        let (message, next) = tail.split_at(length);
        rest = next;
        let step = u16::from_le_bytes([*s0, *s1]);
        now += i64::from(step & 0x7fff) * 100_000;
        let tell = step & 0x8000 != 0;
        let mut out = clock.handle_message(message, now);
        let answers = out
            .iter()
            .filter(|t| ptp::parse(&t.bytes).is_ok_and(|(h, _)| h.message_type == ptp::PDELAY_RESP))
            .count();
        assert!(answers <= 1);
        out.extend(clock.poll(now));
        let mut queue = out;
        let mut rounds = 0;
        while let Some(transmit) = queue.pop() {
            rounds += 1;
            assert!(rounds < 64);
            let (header, _) = ptp::parse(&transmit.bytes).expect("what is sent parses");
            assert_ne!(header.message_type, ptp::DELAY_REQ);
            if let (true, Some(report)) = (tell, transmit.report) {
                queue.extend(clock.sent(report, now + 50_000));
            }
        }
        let peer = clock.peer_delay();
        if let Some(delay) = peer.mean_link_delay_ns {
            assert!((0..=10_000_000).contains(&delay), "{delay}");
        }
        // As measured: below zero too, down to where answers are refused.
        if let Some(delay) = peer.last_link_delay_ns {
            assert!((-1_000_000..=10_000_000).contains(&delay), "{delay}");
        }
        if let Some(ratio) = peer.neighbor_rate_ratio {
            assert!((ratio - 1.0).abs() <= 1e-3, "{ratio}");
        }
        if let Some(path) = clock.status().follower.path_delay_ns {
            assert!(path >= 0, "{path}");
        }
    }
});
