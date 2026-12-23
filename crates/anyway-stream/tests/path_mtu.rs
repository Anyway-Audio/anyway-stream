// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! A stream whose packets are larger than its interface takes whole (SMPTE
//! ST 2110-10 clause 6.3: no fragment leaves a sender), and one that is told
//! so of a later link: AES67-2023 clause 6.1.2 says that a sender should
//! stop at such a message (ICMP type 3, code 4), and this one does not, for
//! anyone can send it.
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

/// The ports of this end's UDP sockets on [`HERE`] (`/proc/net/udp`).
fn ports() -> Vec<u16> {
    let here = format!("{:08X}", u32::from_ne_bytes(HERE.octets()));
    std::fs::read_to_string("/proc/net/udp")
        .unwrap()
        .lines()
        .filter_map(|line| line.split_whitespace().nth(1)?.split_once(':'))
        .filter(|(address, _)| *address == here)
        .map(|(_, port)| u16::from_str_radix(port, 16).unwrap())
        .collect()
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

/// A real one first: a router whose next link takes 1,400 bytes says so,
/// and the stream goes on as it was; no fragment leaves this end.
#[test]
#[ignore = "needs networks of its own: scripts/path-mtu.sh"]
fn a_router_that_says_too_large_changes_nothing_here() {
    if !enabled() {
        return;
    }
    let cut = counter("Ip:", "FragCreates");
    for fragments in [false, true] {
        let told = counter("Icmp:", "InDestUnreachs");
        let mut session = open(HERE, largest(BEYOND, fragments)).unwrap();
        assert!(!session.warnings().join("").contains("MTU"));
        let (went, failed) = send(&mut session, 500);
        assert!(went > 1_000 && failed == 0, "{went} went, {failed} failed");
        assert_eq!(counter("Ip:", "FragCreates"), cut, "none cut here");
        // With DF the router says so; without, it makes the fragments.
        let said = counter("Icmp:", "InDestUnreachs") > told;
        assert_eq!(said, !fragments, "the router's word");
    }
}

/// Forged ones, that name a stream's addresses and ports as anyone may know
/// them, to a unicast address and to a group: every packet goes on, whole,
/// of that stream and of one opened after it.
#[test]
#[ignore = "needs networks of its own: scripts/path-mtu.sh"]
fn a_forged_message_neither_stops_nor_shrinks_a_stream() {
    if !enabled() {
        return;
    }
    let cut = counter("Ip:", "FragCreates");
    // The router itself, and a group on the link to it.
    let neighbour = Ipv4Addr::new(198, 51, 100, 254);
    let group = Ipv4Addr::new(239, 69, 250, 91);
    for fragments in [false, true] {
        for to in [neighbour, group] {
            let what = format!("fragments {fragments}, to {to}");
            let config = largest(to, fragments);
            let destination = SocketAddrV4::new(to, config.port);
            let mut session = open(HERE, config.clone()).unwrap();
            assert_eq!(send(&mut session, 50).1, 0, "{what}");
            let told = counter("Icmp:", "InDestUnreachs");
            for port in ports() {
                for mtu in [576, 1_000] {
                    forge(SocketAddrV4::new(HERE, port), destination, mtu, &[0x80; 64]);
                }
            }
            assert!(
                counter("Icmp:", "InDestUnreachs") > told,
                "{what}: they came"
            );
            let after = |session: &mut SendSession| {
                let (went, failed) = send(session, 100);
                assert!(went > 200 && failed == 0, "{what}: {went}, {failed} failed");
                assert_eq!(counter("Ip:", "FragCreates"), cut, "{what}: whole");
            };
            after(&mut session);
            drop(session);
            after(&mut open(HERE, config).unwrap());
        }
    }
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
