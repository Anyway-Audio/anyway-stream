// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! A session's origin given ([`SendConfig::origin`]): what of a stream's
//! description, announcement and withdrawal it changes. On loopback.

use std::net::{IpAddr, Ipv4Addr, UdpSocket};
use std::time::{Duration, Instant};

use anyway_stream::clock::ClockModel;
use anyway_stream::discovery::Directory;
use anyway_stream::net;
use anyway_stream::proto::sap::{self, SapPacket};
use anyway_stream::proto::sdp::Sdp;
use anyway_stream::send_session::{SendConfig, SendError, SendSession, Tone};

/// The first sender's address, as another computer would keep it.
const GIVEN: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 10);

fn open(
    interface: Ipv4Addr,
    origin: Option<Ipv4Addr>,
    session_id: u64,
) -> Result<SendSession, SendError> {
    let mut config = SendConfig::new("a line", 2);
    config.destination = Some(Ipv4Addr::new(239, 69, 250, 211));
    config.session_id = Some(session_id);
    config.origin = origin;
    let model = ClockModel::fixed(net::local_now_ns(), net::system_tai_ns());
    SendSession::open(interface, config, None, model)
}

/// As [`open`], or `None`, said, where this machine cannot.
fn opened(interface: Ipv4Addr, origin: Option<Ipv4Addr>, session_id: u64) -> Option<SendSession> {
    match open(interface, origin, session_id) {
        Ok(session) => Some(session),
        Err(error) => {
            // 127.0.0.2 is no address of a Mac's loopback interface.
            eprintln!("skipped: no stream can be sent from {interface} here: {error}");
            None
        }
    }
}

fn origin_line(sdp: &str) -> &str {
    sdp.lines().find(|l| l.starts_with("o=")).unwrap()
}

#[test]
fn a_given_origin_is_in_the_description_and_the_filter_names_the_sender() {
    let Some(session) = opened(Ipv4Addr::LOCALHOST, Some(GIVEN), 0x5eed_2001) else {
        return;
    };
    let sdp = session.description();
    let version = session.stream().session_version;
    assert_eq!(
        origin_line(sdp),
        format!("o=- {} {version} IN IP4 192.0.2.10", 0x5eed_2001)
    );
    assert!(
        sdp.contains("a=source-filter: incl IN IP4 239.69.250.211 127.0.0.1\r\n"),
        "{sdp}"
    );
    let stream = Sdp::parse(sdp).unwrap().streams().remove(0);
    assert_eq!(stream.source, Some(Ipv4Addr::LOCALHOST));
    assert_eq!(sdp.matches("192.0.2.10").count(), 1, "{sdp}");
}

/// Nothing changes for a stream that gives none, and the interface's own
/// address given is the same as none.
#[test]
fn with_no_origin_the_description_is_as_before() {
    let Some(without) = opened(Ipv4Addr::LOCALHOST, None, 0x5eed_2002) else {
        return;
    };
    let version = |s: &SendSession| s.stream().session_version;
    let own = open(Ipv4Addr::LOCALHOST, Some(Ipv4Addr::LOCALHOST), 0x5eed_2002).unwrap();
    assert_eq!(
        origin_line(without.description()),
        format!("o=- {} {} IN IP4 127.0.0.1", 0x5eed_2002, version(&without))
    );
    assert_eq!(
        without
            .description()
            .replace(&version(&without).to_string(), &version(&own).to_string()),
        own.description()
    );
}

#[test]
fn two_opens_under_one_origin_from_two_interfaces_have_rising_versions() {
    let Some(first) = opened(Ipv4Addr::LOCALHOST, Some(GIVEN), 0x5eed_2003) else {
        return;
    };
    let Some(second) = opened(Ipv4Addr::new(127, 0, 0, 2), Some(GIVEN), 0x5eed_2003) else {
        return;
    };
    assert!(second.stream().session_version > first.stream().session_version);
    assert_eq!(second.stream().origin, first.stream().origin);
    assert_ne!(second.stream().source, first.stream().source);
}

#[test]
fn an_address_no_host_can_have_is_refused() {
    let elsewhere = [
        Ipv4Addr::UNSPECIFIED,
        Ipv4Addr::BROADCAST,
        Ipv4Addr::new(239, 69, 1, 1),
    ];
    for origin in elsewhere {
        let error = open(Ipv4Addr::LOCALHOST, Some(origin), 0x5eed_2004)
            .err()
            .unwrap();
        assert!(
            matches!(error, SendError::Origin(o) if o == origin),
            "{error}"
        );
        assert!(error.to_string().contains(&origin.to_string()), "{error}");
    }
    // Loopback, for a stream that leaves this machine: refused before any
    // socket is opened (192.0.2.1 is no address here).
    let away = open(
        Ipv4Addr::new(192, 0, 2, 1),
        Some(Ipv4Addr::LOCALHOST),
        0x5eed_2004,
    );
    assert!(matches!(away, Err(SendError::Origin(_))));
}

/// The SAP packets of `session_id` heard within a second or two, until
/// `enough` says so.
fn sap_until(
    socket: &UdpSocket,
    session_id: u64,
    mut each: impl FnMut(&[u8], &SapPacket<'_>) -> bool,
) -> bool {
    let began = Instant::now();
    let mut buf = [0u8; 2048];
    while began.elapsed() < Duration::from_secs(3) {
        let Ok(length) = socket.recv(&mut buf) else {
            continue;
        };
        let Ok(packet) = SapPacket::parse(&buf[..length]) else {
            continue;
        };
        let ours = packet.payload.contains(&format!("o=- {session_id} "));
        if ours && each(&buf[..length], &packet) {
            return true;
        }
    }
    false
}

/// A stream taken over by another sender under the first one's origin: its
/// announcement and its withdrawal carry that origin in the description,
/// and say in the packet who sends them. This crate's own directory knows
/// an announced session by that packet's sender, so it holds two; the
/// description is what a receiver that goes by the `o=` line sees as one.
#[test]
fn a_session_taken_over_is_announced_and_withdrawn_under_the_origin_given() {
    const ID: u64 = 0x5eed_2005;
    let interfaces = [Ipv4Addr::LOCALHOST, Ipv4Addr::new(127, 0, 0, 2)];
    let Ok(socket) = net::open_receiver(sap::MULTICAST, sap::PORT, interfaces[0], true) else {
        return;
    };
    socket
        .set_read_timeout(Some(Duration::from_millis(200)))
        .unwrap();
    let mut directory = Directory::new();
    let mut tone = Tone::new(1000.0, -20.0, 48_000, 2);
    let mut sessions = Vec::new();
    for interface in interfaces {
        let Some(mut session) = opened(interface, Some(GIVEN), ID) else {
            return;
        };
        while session.announced() == 0 {
            session.send_next(&mut tone);
        }
        let heard = sap_until(&socket, ID, |bytes, packet| {
            if packet.origin != IpAddr::V4(interface) {
                return false;
            }
            assert!(!packet.deletion);
            assert!(origin_line(packet.payload).ends_with(" IN IP4 192.0.2.10"));
            directory.handle_packet(bytes, net::local_now_ns());
            true
        });
        if !heard {
            eprintln!("skipped: SAP on loopback is not heard here");
            return;
        }
        sessions.push(session);
    }
    let held = directory
        .sessions()
        .iter()
        .filter(|s| s.session_id() == ID)
        .count();
    assert_eq!(held, 2, "known by who announces it");
    // The second sender withdraws what it announced.
    drop(sessions.pop());
    assert!(sap_until(&socket, ID, |_, packet| {
        if !packet.deletion {
            return false;
        }
        assert_eq!(packet.origin, IpAddr::V4(interfaces[1]));
        assert!(origin_line(packet.payload).ends_with(" IN IP4 192.0.2.10"));
        true
    }));
}
