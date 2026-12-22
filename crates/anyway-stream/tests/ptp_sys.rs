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
use anyway_stream::net::{open_receiver, read_clocks, ClockReading, LinkKind};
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

/// One status of the run, with the clocks read beside it.
struct Seen {
    at: Instant,
    status: PtpSysStatus,
    /// The system clock and the raw clock, read as the status came.
    clocks: ClockReading,
    /// The kernel's frequency adjustment then, ppb.
    freq_ppb: f64,
}

/// What [`fit_while_locked`] measured.
#[derive(Debug)]
struct Fit {
    updates: usize,
    /// The slope of the system clock less the leader, as the follower
    /// measured it, ppb.
    measured_ppb: f64,
    /// The slope of the system clock less the raw clock, read directly,
    /// ppb.
    direct_ppb: f64,
    /// The slope of the first less the second: the follower's error.
    error_ppb: f64,
    /// The least and the greatest frequency adjustment read.
    freq_ppb: (f64, f64),
}

/// The least-squares slope of `y` over `t`.
fn slope(points: &[(f64, f64)]) -> f64 {
    let n = points.len() as f64;
    let (mt, my) = points
        .iter()
        .fold((0.0, 0.0), |(a, b), (t, y)| (a + t / n, b + y / n));
    points.iter().map(|(t, y)| (t - mt) * (y - my)).sum::<f64>()
        / points.iter().map(|(t, _)| (t - mt).powi(2)).sum::<f64>()
}

/// The slopes over the locked statuses of `seen`, on the raw clock's
/// time. An error when there are fewer than 20, or when the system
/// clock was stepped between the follower's reading of it and the one
/// taken here beside the status (the two then differ by the step, which
/// no slope accounts for): to be measured again.
fn fit_while_locked(seen: &[Seen]) -> Result<Fit, String> {
    /// A locked status: the raw clock's time, s; the system clock less
    /// the leader as measured and less the raw clock as read, ns; the
    /// frequency adjustment, ppb.
    struct Point {
        t: f64,
        measured: f64,
        direct: f64,
        freq: f64,
    }
    // Less the first reading's, in whole nanoseconds: the system clock
    // less the raw clock is about 1.8e18 ns, where an f64 steps by 256.
    let against_raw = |c: &ClockReading| c.wall_ns - c.local_ns();
    let first = seen.first().map_or(0, |s| against_raw(&s.clocks));
    let locked: Vec<Point> = seen
        .iter()
        .filter(|s| s.status.sys.state == SysState::Locked)
        .filter_map(|s| {
            Some(Point {
                t: s.clocks.local_ns() as f64 / 1e9,
                measured: s.status.system_offset_ns? as f64,
                direct: (against_raw(&s.clocks) - first) as f64,
                freq: s.freq_ppb,
            })
        })
        .collect();
    if locked.len() < 20 {
        return Err(format!("{} locked updates, fewer than 20", locked.len()));
    }
    let t0 = locked[0].t;
    let series = |f: fn(&Point) -> f64| -> Vec<(f64, f64)> {
        locked.iter().map(|p| (p.t - t0, f(p))).collect()
    };
    let error = series(|p| p.measured - p.direct);
    if let Some(jump) = error
        .windows(2)
        .map(|w| (w[1].1 - w[0].1).abs())
        .find(|j| *j > 50_000.0)
    {
        return Err(format!(
            "the system clock moved {jump:.0} ns between two readings of one update (stepped)"
        ));
    }
    let freqs = locked.iter().map(|p| p.freq);
    Ok(Fit {
        updates: locked.len(),
        measured_ppb: slope(&series(|p| p.measured)),
        direct_ppb: slope(&series(|p| p.direct)),
        error_ppb: slope(&error),
        freq_ppb: (
            freqs.clone().fold(f64::INFINITY, f64::min),
            freqs.fold(f64::NEG_INFINITY, f64::max),
        ),
    })
}

/// The slope is the sum of products over the sum of squares, and the
/// fit says when it has too little or a step to go on.
#[test]
fn the_fit_measures_a_slope_and_refuses_a_step() {
    assert!((slope(&[(0.0, 5.0), (1.0, 7.0), (2.0, 9.0)]) - 2.0).abs() < 1e-9);
    let status = |offset: i64| {
        let mut p = anyway_stream::phc_tools::ptp_sys::PtpSys::new(
            anyway_stream::phc_tools::sys::SysConfig::default(),
            Trust::default(),
            true,
            0.0,
        )
        .status();
        p.sys.state = SysState::Locked;
        p.system_offset_ns = Some(offset);
        p
    };
    // The system clock 20,000 ppb fast of the raw clock, the kernel's
    // figure saying 15,000: the follower measuring 20,000 is right.
    let seen = |step_at: Option<i64>, follower_ppb: i64| -> Vec<Seen> {
        (0..40_i64)
            .map(|k| {
                let local = 1_000_000_000 + k * 250_000_000;
                let gained = k * 250 * 20 + step_at.filter(|at| k >= *at).map_or(0, |_| 80_000);
                Seen {
                    at: Instant::now(),
                    status: status(k * 250 * follower_ppb),
                    clocks: ClockReading {
                        local_before_ns: local,
                        wall_ns: 1_800_000_000_000_000_000 + local + gained,
                        local_after_ns: local,
                    },
                    freq_ppb: 15_000.0,
                }
            })
            .collect()
    };
    let fit = fit_while_locked(&seen(None, 20)).unwrap();
    assert!((fit.direct_ppb - 20_000.0).abs() < 1.0, "{fit:?}");
    assert!((fit.measured_ppb - 20_000.0).abs() < 1.0, "{fit:?}");
    assert!(fit.error_ppb.abs() < 1.0, "{fit:?}");
    assert_eq!(fit.freq_ppb, (15_000.0, 15_000.0));
    // A follower 3,000 ppb off is seen to be.
    let fit = fit_while_locked(&seen(None, 23)).unwrap();
    assert!((fit.error_ppb - 3_000.0).abs() < 1.0, "{fit:?}");
    // A step between the two readings of an update: not fitted.
    let why = fit_while_locked(&seen(Some(20), 20)).unwrap_err();
    assert!(why.contains("stepped"), "{why}");
    assert!(fit_while_locked(&seen(None, 20)[..19]).is_err());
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
        duration: Some(Duration::from_secs(150)),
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
    let statuses: Arc<Mutex<Vec<Seen>>> = Arc::default();
    let stop = Arc::new(AtomicBool::new(false));
    let runner = {
        let (statuses, stop) = (statuses.clone(), stop.clone());
        std::thread::spawn(move || {
            run_ptp_sys_for_test(
                &options,
                network,
                &stop,
                |s| {
                    statuses.lock().unwrap().push(Seen {
                        at: Instant::now(),
                        status: s.clone(),
                        clocks: read_clocks(),
                        freq_ppb: SystemClock.frequency_ppb().unwrap_or(f64::NAN),
                    })
                },
                |n| eprintln!("note: {n}"),
            )
        })
    };

    // Alone for 10 s: past the 6 s a clock that may serve listens.
    std::thread::sleep(Duration::from_secs(10));
    let alone_until = Instant::now();

    let mut lead = PtpConfig::prefer(DOMAIN, 100);
    lead.identity = Some(leader_id);
    let before_leader = (Instant::now(), read_clocks());
    let leader = PtpService::start_for_test(Ipv4Addr::LOCALHOST, lead, network)
        .expect("the leader starts on loopback");

    // Until the copy of the system clock is locked to the leader.
    let started = Instant::now();
    let locked = loop {
        let last = statuses
            .lock()
            .unwrap()
            .last()
            .map(|s| (s.status.clone(), s.clocks));
        if let Some(s) = last.filter(|(s, _)| s.sys.state == SysState::Locked) {
            break Some(s);
        }
        if started.elapsed() > Duration::from_secs(60) {
            break None;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let measured_from = statuses.lock().unwrap().len();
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
    // The slope, from the statuses of those 15 s; measured again, over
    // 15 s more, if the system clock was stepped between two readings
    // (which nothing here can account for). Never passed unmeasured.
    let mut fit = fit_while_locked(&statuses.lock().unwrap()[measured_from..]);
    for _ in 0..2 {
        let Err(why) = &fit else { break };
        eprintln!("measuring again: {why}");
        let from = statuses.lock().unwrap().len();
        std::thread::sleep(Duration::from_secs(15));
        fit = fit_while_locked(&statuses.lock().unwrap()[from..]);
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

    let (locked, locked_clocks) = locked.unwrap_or_else(|| panic!("never locked: {end:?}"));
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
    // raw clock's rate plus whatever the kernel is told to add (the
    // frequency adjustment chronyd sets, an offset it is slewing, an
    // adjtime), so the two part by that much a second: on the bench
    // laptop, -26 µs about 12 s after the leader started was this, not a
    // timestamp error.
    //
    // So the system clock less the leader, as the follower measures it,
    // moves exactly as the system clock less the raw clock does, read
    // here directly beside every status. What is left between the two
    // is the follower's own error, and its slope is asserted: under
    // 1,500 ppb, whatever the kernel did to the system clock meanwhile
    // (a rate changed halfway moves both alike). The kernel's frequency
    // adjustment, read beside every status too, is printed with the
    // system clock's real rate, to show when they differ. (They did on
    // a CI machine: -15,161 ppb read once against a slope of -17,901.)
    let fit = fit.unwrap_or_else(|why| panic!("no slope measured in three tries: {why}"));
    eprintln!(
        "over {} locked updates: system clock - leader {:.0} ppb, system clock - raw clock \
         {:.0} ppb, between them {:.0} ppb; the kernel's frequency adjustment {:.0} to {:.0} ppb",
        fit.updates,
        fit.measured_ppb,
        fit.direct_ppb,
        fit.error_ppb,
        fit.freq_ppb.0,
        fit.freq_ppb.1
    );
    assert!(
        fit.error_ppb.abs() < 1_500.0,
        "the follower's measure of the system clock's rate is {} ppb off: {fit:?}",
        fit.error_ppb
    );
    // And its size: what the system clock gained on the raw clock from
    // the leader's start (when it read the system clock) to the first
    // locked status. The leader reads within its start, taken here as
    // within 3 s of the reading before it.
    let real = locked.system_offset_ns.expect("measured") as f64;
    let against_raw = |c: &ClockReading| c.wall_ns - c.local_ns();
    let expected = (against_raw(&locked_clocks) - against_raw(&before_leader.1)) as f64;
    let since = (locked_clocks.local_ns() - before_leader.1.local_ns()) as f64 / 1e9;
    let rate = expected / since.max(1.0);
    eprintln!(
        "system clock - leader {real} ns; the system clock gained {expected:.0} ns on the raw \
         clock in the {since:.1} s since the leader started ({rate:.0} ppb)"
    );
    assert!(
        (real - expected).abs() < 20_000.0 + rate.abs() * 3.0,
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
        .filter(|s| s.at < alone_until)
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

/// `--ptp-allowed-grandmaster`: with a list that does not name the
/// leader, its Announces are never followed (no leader, no reading, in
/// 20 s beside a serving leader) and the refusal is said by its
/// identity; with the leader listed, it is followed as without a list.
/// On a group and ports of its own.
#[test]
#[ignore = "PTP on loopback; set ANYWAY_STREAM_PTP_TESTS=1 and pass --ignored"]
fn only_a_listed_grandmaster_is_followed() {
    use anyway_stream::ptp_service::AllowedGrandmasters;
    if !env_alias::var("ANYWAY_STREAM_PTP_TESTS").is_ok_and(|v| v == "1") {
        eprintln!("skipped: set ANYWAY_STREAM_PTP_TESTS=1 to run");
        return;
    }
    let network = TestNetwork {
        group: Ipv4Addr::new(239, 255, 80, 14),
        event_port: 47_521,
        general_port: 47_522,
        link: Some(LinkKind::Wired),
    };
    let leader_id = identity(0x11);
    let mut lead = PtpConfig::prefer(DOMAIN, 100);
    lead.identity = Some(leader_id);
    let leader = PtpService::start_for_test(Ipv4Addr::LOCALHOST, lead, network)
        .expect("the leader starts on loopback");

    // One run under `list`, for up to `seconds` or until it is locked:
    // every status, and what was noted.
    let run = |list: &[ClockIdentity], ours: u8, seconds: u64| {
        let mut ptp = PtpConfig::follow(DOMAIN);
        ptp.identity = Some(identity(ours));
        ptp.allowed_grandmasters = Some(AllowedGrandmasters::new(list).unwrap());
        let options = PtpSysOptions {
            interface: Ipv4Addr::LOCALHOST,
            ptp,
            observe: true,
            interval: Duration::from_millis(250),
            duration: Some(Duration::from_secs(seconds)),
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
        let stop = AtomicBool::new(false);
        let mut statuses = Vec::new();
        let mut notes = Vec::new();
        run_ptp_sys_for_test(
            &options,
            network,
            &stop,
            |s| {
                if s.sys.state == SysState::Locked {
                    stop.store(true, Ordering::Relaxed);
                }
                statuses.push(s.clone());
            },
            |n| notes.push(n.to_string()),
        )
        .expect("ptp sys runs observing, unprivileged");
        (statuses, notes)
    };

    // The leader is not on the list.
    let (statuses, notes) = run(&[identity(0x77)], 0xe1, 20);
    assert!(statuses.len() >= 60, "{} updates", statuses.len());
    for s in &statuses {
        assert_eq!(s.leader, None, "an unlisted leader was taken: {s:?}");
        assert_ne!(s.follower, LockState::Locked, "{s:?}");
        assert_eq!(s.system_offset_ns, None, "{s:?}");
        assert_eq!(s.sys.steps, 0, "{s:?}");
    }
    let said = format!("grandmaster {leader_id} is not on the allow-list");
    assert!(
        notes.iter().any(|n| n.contains(&said)),
        "the refusal is said: {notes:?}"
    );

    // The leader is on the list, with another: followed.
    let (statuses, notes) = run(&[identity(0x77), leader_id], 0xe2, 60);
    let last = statuses.last().expect("it ran");
    assert_eq!(last.sys.state, SysState::Locked, "never locked: {last:?}");
    assert_eq!(last.leader.map(|l| l.grandmaster), Some(leader_id));
    assert!(
        !notes.iter().any(|n| n.contains("is not on the allow-list")),
        "nothing refused: {notes:?}"
    );
    // The identities listed are in the old form, which a list made before
    // the identities changed has: said once.
    let old = notes.iter().filter(|n| n.contains("in the old form"));
    assert_eq!(old.count(), 1, "{notes:?}");
    drop(leader);
}
