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

use std::net::Ipv4Addr;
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
    assert_eq!(counter("Ip:", "FragCreates"), cut, "no fragment left");
    drop(session);

    // By default it goes on, in fragments.
    let mut session = open(HERE, largest(BEYOND, true)).unwrap();
    let (went, failed) = send(&mut session, 500);
    assert!(went > 1_000 && failed == 0, "{went} went, {failed} failed");
    assert!(counter("Ip:", "FragCreates") > cut + 1_000);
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
