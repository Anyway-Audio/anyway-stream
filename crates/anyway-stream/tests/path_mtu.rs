// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! A stream whose packets are larger than an interface, or a later link of
//! its path, takes whole: SMPTE ST 2110-10 clause 6.3 (no fragment leaves a
//! sender) and AES67-2023 clause 6.1.2 (a sender told by ICMP type 3, code
//! 4 that a packet was too large stops the stream).
//!
//! Linux only, ignored by default, and does nothing unless
//! `ANYWAY_STREAM_PATH_MTU_TESTS=1`: `scripts/path-mtu.sh` makes the
//! networks it needs, in network namespaces of its own, and runs it. What
//! is counted is the kernel's (`/proc/net/snmp`): the datagrams it cut into
//! fragments, and the ICMP messages of that kind it was sent.
#![cfg(target_os = "linux")]

use std::net::{Ipv4Addr, SocketAddrV4};
use std::time::{Duration, Instant};

use anyway_stream::clock::ClockModel;
use anyway_stream::net;
use anyway_stream::send_session::{SendConfig, SendError, SendSession, Tone};

/// This end's address, on a 1,500 byte interface.
const HERE: Ipv4Addr = Ipv4Addr::new(198, 51, 100, 1);
/// Beyond a router whose second link takes 1,400.
const BEYOND: Ipv4Addr = Ipv4Addr::new(203, 0, 113, 1);
/// On an interface of 1,420 bytes, as a VPN's.
const VPN: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 1);

fn enabled() -> bool {
    let on = std::env::var("ANYWAY_STREAM_PATH_MTU_TESTS").is_ok_and(|v| v == "1");
    if !on {
        eprintln!("skipped: run scripts/path-mtu.sh");
    }
    on
}

/// A counter of `/proc/net/snmp`, by its protocol and name.
fn counter(protocol: &str, name: &str) -> u64 {
    let text = std::fs::read_to_string("/proc/net/snmp").unwrap();
    let mut lines = text.lines().filter(|l| l.starts_with(protocol));
    let (names, values) = (lines.next().unwrap(), lines.next().unwrap());
    let at = names.split(' ').position(|n| n == name).expect(name);
    values.split(' ').nth(at).unwrap().parse().unwrap()
}

/// Packets of 1,480 bytes: 80 channels at 125 us.
fn largest(destination: Ipv4Addr, fragments: bool) -> SendConfig {
    let mut config = SendConfig::new("path mtu", 80);
    config.frames_per_packet = 6;
    config.destination = Some(destination);
    config.fragments = fragments;
    config
}

fn open(from: Ipv4Addr, config: SendConfig) -> Result<SendSession, SendError> {
    let model = ClockModel::fixed(net::local_now_ns(), net::system_tai_ns());
    SendSession::open(from, config, None, model)
}

/// Sends for `ms`: how many packets went, and how many failed.
fn send(session: &mut SendSession, ms: u64) -> (u64, u64) {
    let mut tone = Tone::new(1000.0, -20.0, 48_000, 80);
    let (mut went, mut failed) = (0, 0);
    let began = Instant::now();
    while began.elapsed() < Duration::from_millis(ms) {
        let sent = session.send_next(&mut tone);
        if !sent.resynced {
            went += u64::from(!sent.failed);
            failed += u64::from(sent.failed);
        }
    }
    (went, failed)
}

#[test]
#[ignore = "needs networks of its own: scripts/path-mtu.sh"]
fn a_stream_stops_when_a_later_link_does_not_take_its_packets() {
    if !enabled() {
        return;
    }
    // Without fragments: the packets that left before the router's answer,
    // and none after it.
    let cut = counter("Ip:", "FragCreates");
    let mut session = open(HERE, largest(BEYOND, false)).unwrap();
    assert!(!session.warnings().join("").contains("MTU"));
    let (went, failed) = send(&mut session, 500);
    println!("measured: {went} packets went, {failed} refused");
    assert!(counter("Icmp:", "InDestUnreachs") > 0, "the router said so");
    assert!(failed > 1_000 && went < 200, "{went} went, {failed} failed");
    assert_eq!(send(&mut session, 200).0, 0, "stopped");
    assert_eq!(session.stopped_by_a_link_of(), Some((BEYOND, 1_400)));
    assert_eq!(counter("Ip:", "FragCreates"), cut, "no fragment left");
    drop(session);

    // By default it goes on, in fragments.
    let mut session = open(HERE, largest(BEYOND, true)).unwrap();
    let (went, failed) = send(&mut session, 500);
    assert!(went > 1_000 && failed == 0, "{went} went, {failed} failed");
    assert!(counter("Ip:", "FragCreates") > cut + 1_000);
}

/// An ICMP message of type 3, code 4, as a host at this end forges it: a
/// link takes `mtu` bytes, less than the datagram from `from` to `to` that
/// began so (its UDP payload).
fn forge(from: SocketAddrV4, to: SocketAddrV4, mtu: u16, payload: &[u8]) {
    let sum = |bytes: &[u8]| {
        let mut sum: u32 = bytes
            .chunks(2)
            .map(|c| u32::from(u16::from_be_bytes([c[0], *c.get(1).unwrap_or(&0)])))
            .sum();
        while sum > 0xffff {
            sum = (sum & 0xffff) + (sum >> 16);
        }
        !(sum as u16)
    };
    let mut icmp = vec![3, 4, 0, 0, 0, 0];
    icmp.extend(mtu.to_be_bytes());
    // The IP header quoted, with DF, then UDP's.
    let mut ip = vec![0x45, 0];
    ip.extend(1_480u16.to_be_bytes());
    ip.extend([0, 1, 0x40, 0, 64, 17, 0, 0]);
    ip.extend(from.ip().octets());
    ip.extend(to.ip().octets());
    let header = sum(&ip);
    ip[10..12].copy_from_slice(&header.to_be_bytes());
    icmp.extend(ip);
    icmp.extend(from.port().to_be_bytes());
    icmp.extend(to.port().to_be_bytes());
    icmp.extend(1_460u16.to_be_bytes());
    icmp.extend([0, 0]);
    icmp.extend(payload);
    let check = sum(&icmp);
    icmp[2..4].copy_from_slice(&check.to_be_bytes());
    let raw = socket2::Socket::new(
        socket2::Domain::IPV4,
        socket2::Type::RAW,
        Some(socket2::Protocol::ICMPV4),
    )
    .expect("a raw socket (root in the namespace)");
    raw.send_to(&icmp, &SocketAddrV4::new(*from.ip(), 0).into())
        .unwrap();
}

/// Only a message that quotes a packet of the stream stops it: not one that
/// names its addresses and ports alone, nor one with another SSRC, time or
/// number; and what else comes (a closed port) costs no packet.
#[test]
#[ignore = "needs networks of its own: scripts/path-mtu.sh"]
fn a_forged_message_does_not_stop_the_stream() {
    if !enabled() {
        return;
    }
    // On loopback, to a socket of the test's own, which hears the packets.
    let ear = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    ear.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let to = match ear.local_addr().unwrap() {
        std::net::SocketAddr::V4(to) => to,
        _ => unreachable!(),
    };
    let mut config = largest(*to.ip(), false);
    config.port = to.port();
    let mut session = open(Ipv4Addr::LOCALHOST, config).unwrap();
    assert!(send(&mut session, 50).0 > 100);
    let latest = || {
        ear.set_nonblocking(true).unwrap();
        let mut buf = [0u8; 2_048];
        let mut last = None;
        while let Ok((n, from)) = ear.recv_from(&mut buf) {
            last = Some((buf[..n.min(64)].to_vec(), from));
        }
        let (packet, from) = last.expect("the packets are heard");
        match from {
            std::net::SocketAddr::V4(from) => (packet, from),
            _ => unreachable!(),
        }
    };
    let changed = |packet: &[u8], at: usize| {
        let mut other = packet.to_vec();
        other[at] ^= 1;
        other
    };
    for round in 0..20 {
        let (packet, from) = latest();
        let forged = match round % 5 {
            // Nothing past the UDP header; part of the RTP header.
            0 => Vec::new(),
            1 => packet[..11].to_vec(),
            // Another SSRC, another timestamp, another sequence number.
            2 => changed(&packet, 11),
            3 => changed(&packet, 7),
            _ => changed(&packet, 3),
        };
        for _ in 0..100 {
            forge(from, to, 576, &forged);
        }
        // A size that is no reason to stop.
        forge(from, to, 1_480, &packet);
        let (went, failed) = send(&mut session, 20);
        assert!(
            went > 40 && failed == 0,
            "{round}: {went} went, {failed} failed"
        );
        assert_eq!(session.stopped_by_a_link_of(), None, "{round}");
    }
    // The same with the packet as it was: that one counts.
    let (packet, from) = latest();
    forge(from, to, 576, &packet);
    assert_eq!(send(&mut session, 50).0, 0);
    assert_eq!(session.stopped_by_a_link_of(), Some((*to.ip(), 576)));

    // Nobody at the port: the ICMP messages that say so fail no send.
    let port = ear.local_addr().unwrap().port();
    drop(ear);
    let mut config = largest(Ipv4Addr::LOCALHOST, false);
    config.port = port;
    let mut session = open(Ipv4Addr::LOCALHOST, config).unwrap();
    let refused = counter("Icmp:", "InDestUnreachs");
    let (went, failed) = send(&mut session, 200);
    assert!(counter("Icmp:", "InDestUnreachs") > refused, "they came");
    assert!(went > 1_000 && failed == 0, "{went} went, {failed} failed");
}

#[test]
#[ignore = "needs networks of its own: scripts/path-mtu.sh"]
fn a_stream_too_large_for_its_interface_is_refused_or_warned_of() {
    if !enabled() {
        return;
    }
    let group = Ipv4Addr::new(239, 69, 250, 90);
    let cut = counter("Ip:", "FragCreates");
    let error = match open(VPN, largest(group, false)) {
        Ok(_) => panic!("sent"),
        Err(error) => error.to_string(),
    };
    for part in [
        "1480 bytes",
        "interface vpn0",
        "takes 1420",
        "at most 76 channels",
    ] {
        assert!(error.contains(part), "{part}: {error}");
    }
    let mut session = open(VPN, largest(group, true)).unwrap();
    let warned = session.warnings().join("\n");
    assert!(warned.contains("vpn0 takes 1420"), "{warned}");
    assert_eq!(send(&mut session, 200).1, 0);
    assert!(counter("Ip:", "FragCreates") > cut, "in fragments");
    // What it says to do is right: 76 channels go whole.
    let mut fits = largest(group, false);
    fits.channels = 76;
    let session = open(VPN, fits).expect("76 channels fit");
    assert!(session.warnings().is_empty());
}
