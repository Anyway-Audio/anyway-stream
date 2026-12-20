// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! When a sent stream is announced over SAP, as heard on the wire: with its
//! first packet, then 1, 2, 4, 8 and 16 s later (a burst, so that receivers
//! listening when it starts find it at once even if one announcement is
//! lost), then every 30 s. Receivers that start later wait for the next of
//! those; the interval is the one Dante and the other AES67 devices seen use
//! (30 s), far shorter than RFC 2974 section 3.1's 300 s floor.
//!
//! On the loopback interface only, with the schedule run 100 times as fast
//! (`set_time_scale_for_tests`): 10, 20, 40, 80, 160 ms, then every 300 ms.

use std::net::{Ipv4Addr, UdpSocket};
use std::time::{Duration, Instant};

use anyway_stream::clock::ClockModel;
use anyway_stream::net;
use anyway_stream::proto::sap::{self, SapPacket};
use anyway_stream::send_session::{SendConfig, SendSession, Tone};

const NAME: &str = "sap schedule test";

/// Whether a packet sent to a group out of loopback is heard there.
fn loopback_multicast() -> bool {
    let group = Ipv4Addr::new(239, 69, 250, 251);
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

/// The times (since `began`) at which this test's announcements were heard.
fn heard(listener: &UdpSocket, began: Instant, into: &mut Vec<Duration>) {
    let mut buf = [0u8; 4096];
    while let Ok(n) = listener.recv(&mut buf) {
        let Ok(packet) = SapPacket::parse(&buf[..n]) else {
            continue;
        };
        if !packet.deletion && packet.payload.contains(&format!("s={NAME}\r\n")) {
            into.push(began.elapsed());
        }
    }
}

#[test]
fn a_new_send_announces_at_once_then_in_a_burst_then_every_30_s() {
    if !loopback_multicast() {
        eprintln!("skipped: no multicast on the loopback interface here");
        return;
    }
    let listener = net::open_receiver(sap::MULTICAST, sap::PORT, Ipv4Addr::LOCALHOST, true)
        .expect("a member of SAP's group on loopback");
    listener.set_nonblocking(true).unwrap();
    let group = Ipv4Addr::new(239, 69, 250, 78);
    let _member = net::open_receiver(group, 5004, Ipv4Addr::LOCALHOST, true).unwrap();
    let mut config = SendConfig::new(NAME, 2);
    config.destination = Some(group);
    let model = ClockModel::fixed(net::local_now_ns(), net::system_tai_ns());
    let mut session =
        SendSession::open(Ipv4Addr::LOCALHOST, config, None, model).expect("a session on loopback");
    session.set_time_scale_for_tests(100);
    let mut tone = Tone::new(1000.0, -20.0, 48_000, 2);

    let began = Instant::now();
    session.send_next(&mut tone);
    assert_eq!(session.announced(), 1, "announced with the first packet");
    let mut times = Vec::new();
    // 31 s of burst and two intervals, at a hundredfold: 0.91 s, and some.
    while began.elapsed() < Duration::from_millis(1_050) {
        session.send_next(&mut tone);
        heard(&listener, began, &mut times);
    }
    heard(&listener, began, &mut times);
    let ms: Vec<u128> = times.iter().map(Duration::as_millis).collect();
    assert!(ms.len() >= 8, "heard at {ms:?} ms");
    assert!(ms[0] < 20, "the first is heard at once: {ms:?} ms");
    let gaps: Vec<u128> = ms.windows(2).map(|w| w[1] - w[0]).collect();
    // Scaled: 1, 2, 4, 8, 16 s, then 30 s, 30 s. Each is at least the gap (the
    // schedule never runs early, but for the 1 ms a packet takes) and not much
    // more (a loaded machine may pace a little late).
    for (i, want) in [10u128, 20, 40, 80, 160, 300, 300].into_iter().enumerate() {
        let got = gaps[i];
        assert!(
            got + 2 >= want && got <= want + want / 2 + 20,
            "gap {i} is {got} ms, not about {want} ms: heard at {ms:?} ms"
        );
    }
}
