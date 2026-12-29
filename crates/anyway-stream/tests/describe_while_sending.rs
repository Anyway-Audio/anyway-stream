// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! A send described anew while it sends ([`SendSession::describe`]): the
//! RTP stream runs on, each sequence number and timestamp after the last,
//! and the new description is announced at once as a new version of the
//! same session, with no withdrawal of the old one in between. Heard on the
//! wire: on loopback, or on the interface `ANYWAY_STREAM_TEST_INTERFACE`
//! names; with the variable unset the test skips itself where multicast is
//! not heard on loopback, and fails instead where it is set.

#[path = "../src/env_alias.rs"]
mod env_alias;

use std::net::{Ipv4Addr, UdpSocket};
use std::time::{Duration, Instant};

use anyway_stream::clock::ClockModel;
use anyway_stream::net;
use anyway_stream::proto::rtp::RtpPacket;
use anyway_stream::proto::sap::{self, SapPacket};
use anyway_stream::proto::sdp::Sdp;
use anyway_stream::send_session::{SendConfig, SendSession, Tone};

/// As in `tests/sap_schedule.rs`.
fn interface() -> Option<Ipv4Addr> {
    match env_alias::var("ANYWAY_STREAM_TEST_INTERFACE") {
        Ok(text) => {
            return Some(text.parse().unwrap_or_else(|_| {
                panic!("ANYWAY_STREAM_TEST_INTERFACE must be an IPv4 address, not {text:?}")
            }))
        }
        Err(std::env::VarError::NotPresent) => {}
        Err(error) => panic!("ANYWAY_STREAM_TEST_INTERFACE: {error}"),
    }
    if loopback_multicast() {
        Some(Ipv4Addr::LOCALHOST)
    } else {
        eprintln!("skipped: set ANYWAY_STREAM_TEST_INTERFACE");
        None
    }
}

/// Whether a packet sent to a group out of loopback is heard there.
fn loopback_multicast() -> bool {
    let group = Ipv4Addr::new(239, 69, 250, 252);
    let Ok(listener) = net::open_receiver(group, 0, Ipv4Addr::LOCALHOST, true) else {
        return false;
    };
    let Ok(port) = listener.local_addr().map(|a| a.port()) else {
        return false;
    };
    let Ok(sender) = net::open_sender(Ipv4Addr::LOCALHOST, 1, 0) else {
        return false;
    };
    let _ = listener.set_read_timeout(Some(Duration::from_millis(50)));
    let until = Instant::now() + Duration::from_secs(1);
    let mut buf = [0u8; 16];
    while Instant::now() < until {
        if sender.send_to(b"probe", (group, port)).is_err() {
            return false;
        }
        if listener.recv(&mut buf).is_ok_and(|n| n == 5) {
            return true;
        }
    }
    false
}

/// What was heard of the session: each RTP packet's sequence number and
/// timestamp, and each SAP packet's deletion bit, version and name.
#[derive(Default)]
struct Heard {
    rtp: Vec<(u16, u32)>,
    sap: Vec<(bool, u64, String)>,
}

impl Heard {
    fn take(&mut self, rtp: &UdpSocket, sap: &UdpSocket, session_id: u64) {
        let mut buf = [0u8; 4096];
        while let Ok(n) = rtp.recv(&mut buf) {
            if let Ok(packet) = RtpPacket::parse(&buf[..n]) {
                self.rtp
                    .push((packet.header.sequence, packet.header.timestamp));
            }
        }
        while let Ok(n) = sap.recv(&mut buf) {
            let Ok(packet) = SapPacket::parse(&buf[..n]) else {
                continue;
            };
            if !packet.payload.contains(&format!("o=- {session_id} ")) {
                continue;
            }
            let Ok(sdp) = Sdp::parse(packet.payload) else {
                continue;
            };
            let stream = &sdp.streams()[0];
            self.sap
                .push((packet.deletion, stream.session_version, stream.name.clone()));
        }
    }
}

#[test]
fn a_send_described_anew_runs_on_and_is_announced_at_once() {
    let Some(interface) = interface() else { return };
    let group = Ipv4Addr::new(239, 69, 250, 216);
    let session_id = 0x5eed_3003;
    let sap_in = net::open_receiver(sap::MULTICAST, sap::PORT, interface, true)
        .expect("a member of SAP's group");
    let rtp_in = net::open_receiver(group, 5004, interface, true).expect("a member of the group");
    sap_in.set_nonblocking(true).unwrap();
    rtp_in.set_nonblocking(true).unwrap();
    let mut config = SendConfig::new("Stage amps", 2);
    config.destination = Some(group);
    config.session_id = Some(session_id);
    config.channel_names = vec!["1".into(), "2".into()];
    let model = ClockModel::fixed(net::local_now_ns(), net::system_tai_ns());
    let mut session = SendSession::open(interface, config, None, model).expect("a session");
    let mut tone = Tone::new(1000.0, -20.0, 48_000, 2);
    let mut heard = Heard::default();
    let was = session.stream().session_version;
    for _ in 0..200 {
        session.send_next(&mut tone);
        heard.take(&rtp_in, &sap_in, session_id);
    }
    let announced = session.announced();
    assert!(session
        .describe("Foyer", vec!["Amp L".into(), "Amp R".into()])
        .unwrap());
    // The next packet goes with the new announcement.
    session.send_next(&mut tone);
    assert_eq!(session.announced(), announced + 1);
    for _ in 0..200 {
        session.send_next(&mut tone);
        heard.take(&rtp_in, &sap_in, session_id);
    }
    std::thread::sleep(Duration::from_millis(50));
    heard.take(&rtp_in, &sap_in, session_id);

    // The RTP stream ran on: every packet heard, each one after the last.
    assert_eq!(heard.rtp.len(), 401, "{} heard of 401", heard.rtp.len());
    for pair in heard.rtp.windows(2) {
        let [(seq, ts), (next_seq, next_ts)] = [pair[0], pair[1]];
        assert_eq!(next_seq, seq.wrapping_add(1), "{pair:?}");
        assert_eq!(next_ts, ts.wrapping_add(48), "{pair:?}");
    }
    // Announced under the old name, then under the new at a higher
    // version, and never withdrawn.
    assert!(
        heard.sap.iter().all(|(deletion, ..)| !deletion),
        "{:?}",
        heard.sap
    );
    let first_new = heard
        .sap
        .iter()
        .position(|(_, _, name)| name == "Foyer")
        .expect("the new description announced");
    assert!(first_new > 0, "{:?}", heard.sap);
    assert!(heard.sap[..first_new]
        .iter()
        .all(|(_, version, name)| *version == was && name == "Stage amps"));
    assert!(heard.sap[first_new..]
        .iter()
        .all(|(_, version, name)| *version > was && name == "Foyer"));
    drop(session);
}
