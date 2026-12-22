// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! `anyway ptp sys` (`phc_tools::run::run_ptp_sys`) against this
//! program's own leader on loopback, in domain 113 (never 0), on a group
//! and ports of the test's own (no privilege needed), observing only: it
//! never steers this machine's clock.
//!
//! What it shows: asked to serve by quality on a link given as wired, it
//! still sends nothing at all while it hears no leader, however long
//! (past the 6 s a clock that may serve listens before it does); once a
//! leader serves, it follows it, its copy of the system clock locks to
//! the leader's time, and every message it ever sent is a Delay_Req: no
//! Announce, Sync, Follow_Up, Delay_Resp or management message, to the
//! group or by unicast to the leader's address, and a management GET
//! sent to the group is answered by the leader and never by it.
//!
//! The leader is this program's own clock, which says its time is not
//! traceable (timeTraceable clear, class 248): it is followed here with
//! the trust `--untraceable` gives, within its 1 s limit.
//!
//! Out of scope: the peer delay mechanism (`--ptp-delay-mechanism p2p`),
//! where the follower also answers its peer's Pdelay_Reqs, as the link
//! needs (`tests/peer_delay.rs` covers that exchange).
//!
//! Built only with the `test-hooks` feature, ignored by default, and does
//! nothing unless `ANYWAY_STREAM_PTP_TESTS=1` (then it fails, never
//! skips, if loopback multicast does not work):
//!
//! `ANYWAY_STREAM_PTP_TESTS=1 cargo test -p anyway-stream --features test-hooks --test ptp_sys -- --ignored --nocapture`

#![cfg(target_os = "linux")]

#[path = "../src/env_alias.rs"]
mod env_alias;

use std::net::{Ipv4Addr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyway_stream::follower::LockState;
use anyway_stream::net::{open_receiver, LinkKind};
use anyway_stream::phc_tools::linux::SystemClock;
use anyway_stream::phc_tools::ptp_sys::{PtpSysStatus, Trust};
use anyway_stream::phc_tools::run::{run_ptp_sys_for_test, PtpSysOptions, UtcOffsetOptions};
use anyway_stream::phc_tools::sys::SysState;
use anyway_stream::phc_tools::{Oscillator, ServoKind};
use anyway_stream::proto::ptp::management::{self, action, id, Management, Tlv};
use anyway_stream::proto::ptp::{self, ClockIdentity, Header, PortIdentity};
use anyway_stream::ptp_service::{PtpConfig, PtpService, TestNetwork};

/// A domain of the test's own, never 0.
const DOMAIN: u8 = 113;

fn identity(last: u8) -> ClockIdentity {
    ClockIdentity([0x02, 0, 0, 0xff, 0xfe, 0, 0x13, last])
}

/// What one capturing socket heard: (when, sender's clock, messageType).
type Heard = (Instant, ClockIdentity, u8);

fn capture(socket: UdpSocket, stop: Arc<AtomicBool>) -> std::thread::JoinHandle<Vec<Heard>> {
    std::thread::spawn(move || {
        let mut heard = Vec::new();
        let mut buf = [0u8; 1500];
        while !stop.load(Ordering::Relaxed) {
            // The socket's read timeout is 50 ms.
            if let Ok((n, _)) = socket.recv_from(&mut buf) {
                if let Ok((header, _)) = ptp::parse(&buf[..n]) {
                    if header.domain == DOMAIN {
                        heard.push((Instant::now(), header.source.clock, header.message_type));
                    }
                }
            }
        }
        heard
    })
}

/// A socket bound to loopback's address on `port`, beside the clocks'.
fn unicast_capture(port: u16) -> UdpSocket {
    use socket2::{Domain, Protocol, SockAddr, Socket, Type};
    let s = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)).unwrap();
    s.set_reuse_address(true).unwrap();
    s.set_reuse_port(true).unwrap();
    s.bind(&SockAddr::from(std::net::SocketAddrV4::new(
        Ipv4Addr::LOCALHOST,
        port,
    )))
    .unwrap();
    s.set_read_timeout(Some(Duration::from_millis(50))).unwrap();
    s.into()
}

/// A management GET of DEFAULT_DATA_SET to all clocks in the domain.
fn management_get() -> Vec<u8> {
    management::write(&Management {
        header: Header {
            message_type: ptp::MANAGEMENT,
            domain: DOMAIN,
            flags: 0,
            correction: 0,
            source: PortIdentity {
                clock: identity(0x77),
                port: 1,
            },
            sequence_id: 1,
            log_interval: management::LOG_INTERVAL_NONE,
        },
        target: PortIdentity::ALL,
        starting_boundary_hops: 0,
        boundary_hops: 0,
        action: action::GET,
        tlv: Tlv::Management {
            id: id::DEFAULT_DATA_SET,
            data: &[],
        },
    })
    .unwrap()
}

#[test]
#[ignore = "PTP on loopback; set ANYWAY_STREAM_PTP_TESTS=1 and pass --ignored"]
fn the_system_clock_s_follower_only_ever_sends_delay_requests() {
    if !env_alias::var("ANYWAY_STREAM_PTP_TESTS").is_ok_and(|v| v == "1") {
        eprintln!("skipped: set ANYWAY_STREAM_PTP_TESTS=1 to run");
        return;
    }
    let network = TestNetwork {
        group: Ipv4Addr::new(239, 255, 80, 13),
        event_port: 47_519,
        general_port: 47_520,
        // Wired: a clock asked to serve here would be let.
        link: Some(LinkKind::Wired),
    };
    let ours = identity(0xe0);
    let leader_id = identity(0x10);

    let stop_capture = Arc::new(AtomicBool::new(false));
    let mut captures: Vec<_> = [network.event_port, network.general_port]
        .into_iter()
        .map(|port| {
            let socket = open_receiver(network.group, port, Ipv4Addr::LOCALHOST, true)
                .expect("a capturing socket on loopback");
            capture(socket, stop_capture.clone())
        })
        .collect();
    // And what comes by unicast to the leader's address (loopback's):
    // a socket bound to the address itself is chosen over the clocks'
    // own, bound to any address.
    for port in [network.event_port, network.general_port] {
        captures.push(capture(unicast_capture(port), stop_capture.clone()));
    }

    // Asked to serve by quality, and to steer the card's clock: made a
    // follower whatever it is asked.
    let mut asked = PtpConfig::serve_by_quality(DOMAIN);
    asked.identity = Some(ours);
    asked.steer_card_clock = true;
    let options = PtpSysOptions {
        interface: Ipv4Addr::LOCALHOST,
        ptp: asked,
        observe: true,
        interval: Duration::from_millis(250),
        duration: Some(Duration::from_secs(90)),
        servo: ServoKind::Pi,
        oscillator: Oscillator::CRYSTAL,
        utc: UtcOffsetOptions {
            given: Some(37),
            leap_file: None,
        },
        alongside: false,
        trust: Trust {
            untraceable: true,
            ..Trust::default()
        },
        step_limit_ns: 0.0,
    };
    let statuses: Arc<Mutex<Vec<(Instant, PtpSysStatus)>>> = Arc::default();
    let stop = Arc::new(AtomicBool::new(false));
    let runner = {
        let (statuses, stop) = (statuses.clone(), stop.clone());
        std::thread::spawn(move || {
            run_ptp_sys_for_test(
                &options,
                network,
                &stop,
                |s| statuses.lock().unwrap().push((Instant::now(), s.clone())),
                |n| eprintln!("note: {n}"),
            )
        })
    };

    // Alone for 10 s: past the 6 s a clock that may serve listens.
    std::thread::sleep(Duration::from_secs(10));
    let alone_until = Instant::now();

    let mut lead = PtpConfig::prefer(DOMAIN, 100);
    lead.identity = Some(leader_id);
    let leader = PtpService::start_for_test(Ipv4Addr::LOCALHOST, lead, network)
        .expect("the leader starts on loopback");

    // Until the copy of the system clock is locked to the leader.
    let started = Instant::now();
    let locked = loop {
        let last = statuses.lock().unwrap().last().map(|(_, s)| s.clone());
        if let Some(s) = last.filter(|s| s.sys.state == SysState::Locked) {
            break Some(s);
        }
        if started.elapsed() > Duration::from_secs(60) {
            break None;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let leader_started = started;
    let freq_ppb = SystemClock.frequency_ppb().unwrap_or(0.0);
    // A management GET to the group: the leader answers it, the
    // follower never does.
    let asker = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    asker
        .set_read_timeout(Some(Duration::from_millis(200)))
        .unwrap();
    asker.set_multicast_ttl_v4(0).unwrap();
    asker
        .send_to(&management_get(), (network.group, network.general_port))
        .unwrap();
    // A few seconds more locked, gathering answers.
    let mut answers = Vec::new();
    let until = Instant::now() + Duration::from_secs(15);
    let mut buf = [0u8; 1500];
    while Instant::now() < until {
        if let Ok((n, _)) = asker.recv_from(&mut buf) {
            if let Ok((header, _)) = ptp::parse(&buf[..n]) {
                answers.push(header.source.clock);
            }
        }
    }
    stop.store(true, Ordering::Relaxed);
    let end = runner
        .join()
        .unwrap()
        .expect("ptp sys runs observing, unprivileged");
    drop(leader);
    std::thread::sleep(Duration::from_millis(200));
    stop_capture.store(true, Ordering::Relaxed);
    let heard: Vec<Heard> = captures
        .into_iter()
        .flat_map(|c| c.join().unwrap())
        .collect();

    let locked = locked.unwrap_or_else(|| panic!("never locked: {end:?}"));
    eprintln!("locked: {locked:?}");
    assert!(locked.observe);
    assert_eq!(locked.follower, LockState::Locked);
    let l = locked.leader.expect("the leader is named");
    assert_eq!(l.grandmaster, leader_id);
    assert!(l.path_delay_ns.is_some());
    assert!(
        locked.sys.offset_ns.unwrap().abs() < 50_000.0,
        "the copy within 50 µs of the leader: {locked:?}"
    );
    // The leader serves this machine's system clock as read once at its
    // start, run on the raw clock since; the system clock runs at the
    // raw clock's rate plus the kernel's frequency adjustment (what
    // chronyd sets), so the two part by that much a second: on the bench
    // laptop, -26 µs about 12 s after the leader started was this, not a
    // timestamp error.
    // Its slope while locked is the kernel's frequency adjustment and
    // nothing else (the raw clock's own rate cancels): fitted over the
    // locked updates.
    let points: Vec<(f64, f64)> = statuses
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, s)| s.sys.state == SysState::Locked)
        .filter_map(|(at, s)| {
            Some((
                at.duration_since(alone_until).as_secs_f64(),
                s.system_offset_ns? as f64,
            ))
        })
        .collect();
    let n = points.len() as f64;
    let (mt, my) = points
        .iter()
        .fold((0.0, 0.0), |(a, b), (t, y)| (a + t / n, b + y / n));
    let slope = points.iter().map(|(t, y)| (t - mt) * (y - my)).sum::<f64>()
        / points.iter().map(|(t, _)| (t - mt).powi(2)).sum::<f64>();
    eprintln!(
        "slope of system clock - leader over {} locked updates: {slope:.0} ppb, the kernel's \
         adjustment {freq_ppb:.0} ppb",
        points.len()
    );
    assert!(points.len() >= 20, "{} locked updates", points.len());
    assert!(
        (slope - freq_ppb).abs() < 1_500.0,
        "slope {slope} ppb, kernel {freq_ppb} ppb"
    );
    let real = locked.system_offset_ns.expect("measured") as f64;
    let since = (leader_started.elapsed().as_secs_f64() - 15.0).max(0.0);
    let expected = freq_ppb * since;
    eprintln!(
        "system clock - leader {real} ns; the kernel's {freq_ppb:.0} ppb over about {since:.1} s since the leader started: {expected:.0} ns"
    );
    assert!(
        (real - expected).abs() < 20_000.0 + freq_ppb.abs() * 3.0,
        "{real} ns, expected about {expected} ns"
    );
    assert!(
        answers.contains(&leader_id),
        "the leader answered the GET: {answers:?}"
    );
    assert!(
        !answers.contains(&ours),
        "the follower never answers management"
    );

    // While alone, nothing reported a leader and nothing was sent.
    let alone = statuses
        .lock()
        .unwrap()
        .iter()
        .filter(|(at, _)| *at < alone_until)
        .count();
    assert!(alone >= 30, "it ran while alone: {alone} updates");

    assert!(
        !heard
            .iter()
            .any(|(at, c, _)| *c == ours && *at < alone_until),
        "nothing sent while no leader was heard"
    );
    let from_us: Vec<u8> = heard
        .iter()
        .filter(|(_, clock, _)| *clock == ours)
        .map(|(_, _, t)| *t)
        .collect();
    let from_leader = heard.iter().filter(|(_, c, _)| *c == leader_id).count();
    eprintln!(
        "heard {} messages, {from_leader} from the leader, {} from the follower",
        heard.len(),
        from_us.len()
    );
    assert!(from_leader > 0, "the capture heard the leader");
    assert!(
        from_us.iter().all(|&t| t == ptp::DELAY_REQ),
        "only Delay_Reqs from the follower, never an Announce: {from_us:?}"
    );
    assert!(!from_us.is_empty(), "it asked for the path delay");
    assert!(!from_us.contains(&ptp::ANNOUNCE));
}
