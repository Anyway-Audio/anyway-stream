// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! A unicast stream and its receiver, both of this crate, on loopback
//! (AES67-2023 6.3): the receiver goes, the stream stops, and goes on when
//! it is back; and none of it costs the sending thread an allocation. How
//! long each case takes, and the other cases, between real programs and
//! networks: `scripts/keepalive-lab.py`.

use std::net::{Ipv4Addr, UdpSocket};
use std::sync::atomic::{AtomicU16, Ordering};
use std::time::{Duration, Instant};

use anyway_stream::clock::ClockModel;
use anyway_stream::keepalive::{KeepAlive, KeepAliveState, StopReason};
use anyway_stream::net;
use anyway_stream::receive_session::{
    ReceiveClock, ReceiveOptions, ReceiveSession, ReceiveTarget, StreamDescription,
};
use anyway_stream::send_session::{SecondaryLeg, SendConfig, SendSession, Tone};

mod common;
use common::counted;

#[global_allocator]
static ALLOCATOR: common::Counting = common::Counting;

const HERE: Ipv4Addr = Ipv4Addr::LOCALHOST;

/// Two free ports in a row.
fn two_ports() -> u16 {
    // Each pair once, and none that a system gives by itself: another test
    // that runs beside this one would have the second port.
    static NEXT: AtomicU16 = AtomicU16::new(23000);
    (0..100)
        .find_map(|_| {
            let port = NEXT.fetch_add(2, Ordering::Relaxed);
            UdpSocket::bind((HERE, port)).ok()?;
            UdpSocket::bind((HERE, port + 1)).ok()?;
            Some(port)
        })
        .expect("two free ports")
}

fn open(port: u16, change: impl FnOnce(&mut SendConfig)) -> SendSession {
    let mut config = SendConfig::new("keep-alive", 2);
    config.destination = Some(HERE);
    config.port = port;
    config.keep_alive = KeepAlive::Stop;
    change(&mut config);
    let model = ClockModel::fixed(net::local_now_ns(), net::system_tai_ns());
    SendSession::open(HERE, config, None, model).expect("a unicast stream opens")
}

fn receive(session: &SendSession) -> ReceiveSession {
    let stream = session.stream();
    ReceiveSession::start_with(
        ReceiveTarget::one(HERE, stream),
        ReceiveClock::Ptp(None),
        ReceiveOptions::default(),
        StreamDescription::of(stream),
    )
    .expect("received")
}

fn tone() -> Tone {
    Tone::new(1000.0, -20.0, 48_000, 2)
}

/// Sends until the first leg's state is as `wanted`, for at most `most`.
fn until(
    session: &mut SendSession,
    tone: &mut Tone,
    most: Duration,
    wanted: impl Fn(KeepAliveState) -> bool,
) -> Option<Duration> {
    let (began, reader) = (Instant::now(), session.keep_alive(0).expect("watched"));
    while began.elapsed() < most {
        assert!(!session.send_next(tone).failed);
        if wanted(reader.status().state) {
            return Some(began.elapsed());
        }
    }
    None
}

#[test]
fn a_unicast_stream_ends_with_its_receiver_and_goes_on_with_the_next() {
    let mut session = open(two_ports(), |_| {});
    let mut tone = tone();
    let receiver = receive(&session);
    let reporting = |state| state == KeepAliveState::Reporting;
    until(&mut session, &mut tone, Duration::from_secs(10), reporting).expect("it reports");
    let counts = receiver.counts();
    assert_eq!(counts.rejected, 0, "a report is no packet of the stream");
    drop(receiver);
    let stopped = until(&mut session, &mut tone, Duration::from_secs(15), |state| {
        state.is_stopped()
    });
    assert!(stopped.is_some(), "a goodbye ends it");
    assert!(session.stopped());

    // Something listens there now, and sends no reports: what goes out is
    // silent, and its numbers and times say that the stream went on. It is
    // no failure. Where this system lets us ping, the stream then goes on.
    let raw = UdpSocket::bind((HERE, session.stream().port)).unwrap();
    raw.set_nonblocking(true).unwrap();
    let held = session.leg_stopped_packets(0);
    let (mut packets, mut silent) = (Vec::new(), true);
    for _ in 0..12_000 {
        if !session.stopped() {
            break;
        }
        assert!(!session.send_next(&mut tone).failed);
        let mut buffer = [0u8; 1500];
        while let Ok(length) = raw.recv(&mut buffer) {
            if !session.stopped() {
                break;
            }
            silent &= buffer[12..length].iter().all(|byte| *byte == 0);
            packets.push((
                u16::from_be_bytes([buffer[2], buffer[3]]),
                u32::from_be_bytes([buffer[4], buffer[5], buffer[6], buffer[7]]),
            ));
        }
    }
    drop(raw);
    assert!(session.leg_stopped_packets(0) - held > 2_000);
    if session.keep_alive(0).unwrap().status().can_ping {
        assert!(!session.stopped() && silent);
        // One look: 20 a second, for 3.5 s and until a ping asked for at its
        // end is answered, 7 s at most (the rules in keepalive/judge.rs, 4).
        // On a busy machine that answer comes late.
        assert!((35..=145).contains(&packets.len()), "{}", packets.len());
        let (first, last) = (packets[0], packets[packets.len() - 1]);
        assert_eq!(
            u32::from(last.0.wrapping_sub(first.0)) * 48,
            last.1.wrapping_sub(first.1)
        );
    } else {
        assert!(packets.is_empty() && session.stopped());
    }

    let _receiver = receive(&session);
    let back = until(&mut session, &mut tone, Duration::from_secs(10), reporting);
    assert!(back.expect("it goes on") < Duration::from_secs(5));
    let before = session.sent();
    for _ in 0..500 {
        session.send_next(&mut tone);
    }
    assert!(session.sent() - before > 400);
}

#[test]
fn a_closed_port_ends_the_stream_after_half_a_minute() {
    let mut session = open(two_ports(), |_| {});
    let stopped = until(
        &mut session,
        &mut tone(),
        Duration::from_secs(60),
        |state| state == KeepAliveState::Stopped(StopReason::Refused),
    );
    let stopped = stopped.expect("stopped");
    assert!(stopped >= Duration::from_secs(29), "{stopped:?}");
    assert!(stopped <= Duration::from_secs(40), "{stopped:?}");
}

/// The refusals of a closed port are heard on the media socket itself on
/// Windows: no packet fails for it, and none leaves later. That they are
/// heard meanwhile is shown at the end, when they stop the stream.
#[test]
fn refusals_neither_end_nor_slow_the_sends() {
    let mut worst = [Duration::ZERO; 2];
    for (n, open_port) in [true, false].into_iter().enumerate() {
        let port = two_ports();
        let _there = open_port.then(|| UdpSocket::bind((HERE, port)).unwrap());
        let mut session = open(port, |_| {});
        let mut tone = tone();
        let mut took = Vec::with_capacity(5_000);
        let mut last = Instant::now();
        for _ in 0..5_000 {
            let sent = session.send_next(&mut tone);
            assert!(!sent.failed && !sent.stopped);
            took.push(last.elapsed());
            last = Instant::now();
        }
        assert_eq!(session.sent(), 5_000);
        took.sort();
        worst[n] = took[took.len() * 9 / 10];
        if !open_port {
            let refused = KeepAliveState::Stopped(StopReason::Refused);
            let most = Duration::from_secs(40);
            until(&mut session, &mut tone, most, |state| state == refused).expect("heard");
        }
    }
    println!("9 of 10 packets within {worst:?} of the last: port open, closed");
    assert!(worst[1] < worst[0] + Duration::from_millis(10), "{worst:?}");
}

/// Unless a program asks for it, nothing stops.
#[test]
fn by_default_the_receiver_is_only_watched() {
    let config = SendConfig::new("default", 2);
    assert_eq!(config.keep_alive, KeepAlive::Watch);
    assert!(config.reports);
}

#[test]
fn a_multicast_stream_and_one_told_not_to_have_no_keep_alive() {
    let session = open(two_ports(), |c| c.keep_alive = KeepAlive::Off);
    assert!(session.keep_alive(0).is_none());
    assert!(!session.stopped());
    let group = open(5004, |c| {
        c.destination = Some(Ipv4Addr::new(239, 69, 250, 91))
    });
    assert!(group.keep_alive(0).is_none());
}

/// Each leg's receiver is judged for itself (SMPTE ST 2022-7).
#[test]
fn one_leg_of_two_ends_alone() {
    let (port, other) = (two_ports(), two_ports());
    let mut session = open(port, |c| {
        let mut second = SecondaryLeg::new(HERE);
        // One address on two ports is refused; Linux has the whole of
        // 127.0.0.0/8, the others only this one.
        second.interface = match cfg!(target_os = "linux") {
            true => Ipv4Addr::new(127, 0, 0, 2),
            false => HERE,
        };
        second.destination = Some(second.interface);
        second.port = Some(other);
        if cfg!(target_os = "linux") {
            c.secondary = Some(second);
        }
    });
    if session.leg_count() == 1 {
        return;
    }
    let _first = UdpSocket::bind((HERE, port)).unwrap();
    let (mut tone, second) = (tone(), session.keep_alive(1).unwrap());
    let began = Instant::now();
    while !second.status().state.is_stopped() {
        assert!(began.elapsed() < Duration::from_secs(60), "not stopped");
        session.send_next(&mut tone);
    }
    assert!(!session.stopped());
    assert!(!session.keep_alive(0).unwrap().status().state.is_stopped());
    let before = (session.leg_sent(0), session.leg_sent(1));
    for _ in 0..1000 {
        let sent = session.send_next(&mut tone);
        assert!(!sent.failed && !sent.stopped);
    }
    assert!(session.leg_sent(0) - before.0 > 900);
    assert!(session.leg_sent(1) - before.1 <= 1);
}

#[test]
fn the_sending_thread_allocates_nothing_for_it() {
    let mut session = open(two_ports(), |_| {});
    let _receiver = receive(&session);
    let mut tone = tone();
    for _ in 0..50 {
        session.send_next(&mut tone);
    }
    let done = counted(|| {
        for _ in 0..3_000 {
            session.send_next(&mut tone);
        }
    });
    assert_eq!(done, (0, 0));
}
