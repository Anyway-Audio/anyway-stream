// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! A stream is sent from a real-time thread: once the first packet has
//! gone, `send_next` neither allocates nor frees, whatever it does in the
//! packet: send it, announce the stream again, or look at the clock.
//!
//! The session is on the loopback interface, so that nothing is sent to a
//! real network, and its announcement schedule is run a thousand times as
//! fast: the 1, 2, 4, 8, 16 s of the burst and the 30 s between the
//! announcements after it pass in milliseconds, and about 1.5 s of waiting
//! is more than 70 s of stream time.
//!
//! A stream sent on two legs (SMPTE ST 2022-7) is proved the same way:
//! the second leg is another loopback address on Linux (127.0.0.2), the
//! same one elsewhere, to a group of its own.
//!
//! A session with a clock service is proved in `send_no_alloc_clock.rs`,
//! which needs the `test-hooks` feature.
//!
//! Each group sent to, the announcements' included, has a member on this
//! machine while the test runs: on Windows a send on loopback to a group
//! no socket of the machine has joined fails (WSAENETUNREACH; see
//! send_session's a_session_sends_on_loopback_to_a_heard_and_an_unheard_group).

use std::net::{Ipv4Addr, UdpSocket};

use paradiso::clock::ClockModel;
use paradiso::net;
use paradiso::proto::sap;
use paradiso::send_session::{SecondaryLeg, SendConfig, SendSession, Tone};

mod common;
use common::counted;

#[global_allocator]
static ALLOCATOR: common::Counting = common::Counting;

/// Members on loopback of `groups` (port 5004) and of SAP's group, held
/// for as long as the sockets are.
fn members(groups: &[Ipv4Addr]) -> Vec<UdpSocket> {
    let mut held = vec![
        net::open_receiver(sap::MULTICAST, sap::PORT, Ipv4Addr::LOCALHOST, true)
            .expect("a member of SAP's group on loopback"),
    ];
    for group in groups {
        held.push(
            net::open_receiver(*group, 5004, Ipv4Addr::LOCALHOST, true)
                .expect("a member on loopback"),
        );
    }
    held
}

#[test]
fn sending_a_stream_allocates_nothing() {
    // The count sees what it should.
    assert_eq!(
        counted(|| drop(std::hint::black_box(vec![0u8; 64]))),
        (1, 1)
    );

    let mut config = SendConfig::new("no alloc test", 2);
    config.destination = Some(Ipv4Addr::new(239, 69, 250, 77));
    let _members = members(&[Ipv4Addr::new(239, 69, 250, 77)]);
    let model = ClockModel::fixed(net::local_now_ns(), net::system_tai_ns());
    let mut session = match SendSession::open(Ipv4Addr::LOCALHOST, config, None, model) {
        Ok(session) => session,
        Err(error) => {
            eprintln!("skipped: no multicast on the loopback interface here: {error}");
            return;
        }
    };
    session.set_time_scale_for_tests(1000);
    let mut tone = Tone::new(1000.0, -20.0, 48_000, 2);

    // Warm-up: the first packet, the first announcement, and the one-time
    // set-up of the sleeps.
    for _ in 0..20 {
        session.send_next(&mut tone);
    }
    let (sent, announced) = (session.sent(), session.announced());
    assert!(announced >= 1, "the stream has been announced");

    // 1,500 packets: 1.5 s of waiting, and 1,500 s of announcement
    // schedule at a thousandfold speed.
    let (allocations, frees) = counted(|| {
        for _ in 0..1_500 {
            let sent = session.send_next(&mut tone);
            assert!(!sent.failed && !sent.resynced);
        }
    });
    let packets = session.sent() - sent;
    let announcements = session.announced() - announced;
    eprintln!(
        "{packets} packets, {announcements} announcements: {allocations} allocations, {frees} frees"
    );
    assert!(packets >= 1_400, "{packets} packets");
    // Many announcements, the burst's among them: 5 in the burst's 31 s
    // and one every 30 s after, so more than two dozen in 1,500 s.
    assert!(announcements >= 25, "{announcements} announcements");
    assert_eq!((allocations, frees), (0, 0));
}

#[test]
fn sending_a_stream_on_two_legs_allocates_nothing() {
    let mut config = SendConfig::new("no alloc two legs", 2);
    config.destination = Some(Ipv4Addr::new(239, 69, 253, 20));
    let mut secondary = SecondaryLeg::new(if cfg!(target_os = "linux") {
        Ipv4Addr::new(127, 0, 0, 2)
    } else {
        Ipv4Addr::LOCALHOST
    });
    secondary.destination = Some(Ipv4Addr::new(239, 69, 253, 21));
    config.secondary = Some(secondary);
    let _members = members(&[
        Ipv4Addr::new(239, 69, 253, 20),
        Ipv4Addr::new(239, 69, 253, 21),
    ]);
    let model = ClockModel::fixed(net::local_now_ns(), net::system_tai_ns());
    let mut session = match SendSession::open(Ipv4Addr::LOCALHOST, config, None, model) {
        Ok(session) => session,
        Err(error) => {
            eprintln!("skipped: no multicast on the loopback interface here: {error}");
            return;
        }
    };
    assert_eq!(session.leg_count(), 2);
    session.set_time_scale_for_tests(1000);
    let mut tone = Tone::new(1000.0, -20.0, 48_000, 2);
    for _ in 0..20 {
        session.send_next(&mut tone);
    }
    let (sent, announced) = (session.sent(), session.announced());
    let (allocations, frees) = counted(|| {
        for _ in 0..1_500 {
            let sent = session.send_next(&mut tone);
            assert!(!sent.failed && !sent.resynced);
        }
    });
    let packets = session.sent() - sent;
    let announcements = session.announced() - announced;
    eprintln!(
        "two legs: {packets} packets ({} and {} on the legs), {announcements} announcements: \
         {allocations} allocations, {frees} frees",
        session.leg_sent(0),
        session.leg_sent(1)
    );
    assert!(packets >= 1_400, "{packets} packets");
    assert_eq!(session.leg_sent(0), session.leg_sent(1));
    assert_eq!(session.leg_sent(0), session.sent());
    assert!(announcements >= 25, "{announcements} announcements");
    assert_eq!((allocations, frees), (0, 0));
}
