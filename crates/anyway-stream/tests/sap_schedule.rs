// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! When a sent stream is announced over SAP: with its first packet, then 1,
//! 2, 4, 8 and 16 s later (a burst, so that receivers listening when it
//! starts find it at once even if one announcement is lost), then every
//! 30 s. Receivers that start later wait for the next of those; the interval
//! is the one Dante and the other AES67 devices seen use (30 s), far shorter
//! than RFC 2974 section 3.1's 300 s floor.
//!
//! The schedule is run 100 times as fast (`set_time_scale_for_tests`): 10,
//! 20, 40, 80, 160 ms, then every 300 ms.
//!
//! * The schedule itself is timed from the sending side, around each
//!   `send_next` that announced (`SendSession::announced` rising): the time
//!   just before the call and just after it bound when the announcement
//!   went. The schedule waits from the moment an announcement goes, so two
//!   announcements are never closer than the wait, however late a call
//!   runs on a loaded machine; that is the bound checked. Needs no
//!   multicast to be heard, so it runs everywhere.
//! * That they reach the wire is checked by hearing them, on the loopback
//!   interface or on the one `ANYWAY_STREAM_TEST_INTERFACE` names: with
//!   the variable unset the test probes loopback and skips itself where
//!   multicast is not heard there; set, it fails instead.

#[path = "../src/env_alias.rs"]
mod env_alias;

use std::net::{Ipv4Addr, UdpSocket};
use std::time::{Duration, Instant};

use anyway_stream::clock::ClockModel;
use anyway_stream::net;
use anyway_stream::proto::sap::{self, SapPacket};
use anyway_stream::send_session::{SendConfig, SendSession, Tone};

/// The scaled waits between announcements, in ms: the burst's, then two of
/// the steady interval.
const WAITS_MS: [u64; 7] = [10, 20, 40, 80, 160, 300, 300];

/// The interface the wire test uses: as in `tests/sessions.rs`, the one
/// whose address is in `ANYWAY_STREAM_TEST_INTERFACE`, or else loopback if
/// multicast is heard there, or else none (skipped).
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

/// A session named `name` on `interface` to `group`, its schedule 100 times
/// as fast.
fn open(interface: Ipv4Addr, name: &str, group: Ipv4Addr) -> SendSession {
    let mut config = SendConfig::new(name, 2);
    config.destination = Some(group);
    let model = ClockModel::fixed(net::local_now_ns(), net::system_tai_ns());
    let mut session =
        SendSession::open(interface, config, None, model).expect("a session on loopback");
    session.set_time_scale_for_tests(100);
    session
}

/// Sends for `run`, and gives, for each announcement made, the times since
/// `began` just before and just after the `send_next` that made it; on
/// every pass, `also` is called.
fn announcements(
    session: &mut SendSession,
    run: Duration,
    mut also: impl FnMut(),
) -> Vec<(Duration, Duration)> {
    let mut tone = Tone::new(1000.0, -20.0, 48_000, 2);
    let began = Instant::now();
    let mut made = Vec::new();
    while began.elapsed() < run {
        let count = session.announced();
        let before = began.elapsed();
        session.send_next(&mut tone);
        let after = began.elapsed();
        for _ in count..session.announced() {
            made.push((before, after));
        }
        also();
    }
    made
}

#[test]
fn a_new_send_announces_at_once_then_in_a_burst_then_every_30_s() {
    let group = Ipv4Addr::new(239, 69, 250, 78);
    // A member of the groups sent to: on Windows a send on loopback to a
    // group no socket has joined fails (see send_no_alloc.rs).
    let _members = [
        net::open_receiver(sap::MULTICAST, sap::PORT, Ipv4Addr::LOCALHOST, true),
        net::open_receiver(group, 5004, Ipv4Addr::LOCALHOST, true),
    ];
    let mut session = open(Ipv4Addr::LOCALHOST, "sap schedule test", group);
    // 31 s of burst and two intervals, at a hundredfold: 0.91 s, and some.
    let made = announcements(&mut session, Duration::from_millis(1_050), || {});
    assert!(made.len() >= 8, "{made:?}");
    // The first goes with the first packet.
    assert!(made[0].0 < Duration::from_millis(5), "{made:?}");
    for (i, want) in WAITS_MS.into_iter().enumerate() {
        let want = Duration::from_millis(want);
        // Never sooner than the wait: the time between the two
        // announcements is at most the time from just before the first's
        // call to just after the second's.
        let longest = made[i + 1].1 - made[i].0;
        assert!(
            longest >= want,
            "announcements {i} and {} closer than {want:?}: {made:?}",
            i + 1
        );
        // Not much later than it either, on a machine that is not stalled
        // for long (generous: the bound is for a schedule gone wrong, such
        // as one waiting the steady interval inside the burst).
        let shortest = made[i + 1].0.saturating_sub(made[i].1);
        assert!(
            shortest <= want * 2 + Duration::from_millis(50),
            "announcements {i} and {} {shortest:?} apart, not about {want:?}: {made:?}",
            i + 1
        );
    }
}

#[test]
fn the_announcements_are_heard_on_the_wire() {
    let Some(interface) = interface() else { return };
    const NAME: &str = "sap schedule wire test";
    let listener = net::open_receiver(sap::MULTICAST, sap::PORT, interface, true)
        .expect("a member of SAP's group");
    listener.set_nonblocking(true).unwrap();
    let group = Ipv4Addr::new(239, 69, 250, 79);
    let _member = net::open_receiver(group, 5004, interface, true).unwrap();
    let mut session = open(interface, NAME, group);
    let mut heard = 0usize;
    let mut take = |listener: &UdpSocket| {
        let mut buf = [0u8; 4096];
        while let Ok(n) = listener.recv(&mut buf) {
            if let Ok(packet) = SapPacket::parse(&buf[..n]) {
                if !packet.deletion && packet.payload.contains(&format!("s={NAME}\r\n")) {
                    heard += 1;
                }
            }
        }
    };
    let made = announcements(&mut session, Duration::from_millis(1_050), || {
        take(&listener)
    });
    std::thread::sleep(Duration::from_millis(50));
    take(&listener);
    assert!(made.len() >= 8, "{made:?}");
    // Every announcement made is heard (one may be lost on a busy machine).
    assert!(
        heard + 1 >= made.len() && heard >= 7,
        "{heard} heard of {}",
        made.len()
    );
}
