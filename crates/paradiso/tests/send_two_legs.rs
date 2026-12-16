// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! A stream sent on two legs (SMPTE ST 2022-7), on loopback only.
//!
//! The two legs are two loopback addresses, each sending to a group of its
//! own: 127.0.0.1 and, on Linux, 127.0.0.2 (the whole of 127.0.0.0/8 is
//! the loopback interface's there). Elsewhere both legs send from
//! 127.0.0.1, to two groups, which is the "two groups from one source"
//! form of a duplicated stream. Nothing here leaves the machine.
//!
//! Built only with the `test-hooks` feature, for the hook that makes one
//! leg's sends fail:
//!
//! `cargo test -p paradiso --features test-hooks --test send_two_legs`

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use paradiso::clock::ClockModel;
use paradiso::net;
use paradiso::proto::sap::{self, SapPacket};
use paradiso::proto::sdp::{DupError, Sdp};
use paradiso::send_session::{SecondaryLeg, SendConfig, SendError, SendSession, Tone};

/// The first leg's address.
const LEG_A: Ipv4Addr = Ipv4Addr::LOCALHOST;

/// The second leg's address: another loopback address where the system
/// has one, else the first's.
fn leg_b() -> Ipv4Addr {
    if cfg!(target_os = "linux") {
        Ipv4Addr::new(127, 0, 0, 2)
    } else {
        Ipv4Addr::LOCALHOST
    }
}

fn free_running() -> ClockModel {
    ClockModel::fixed(net::local_now_ns(), 1_797_000_000_000_000_000)
}

/// A two-leg config: leg A to `group_a`, leg B to `group_b`, port 5004.
fn two_legs(name: &str, group_a: Ipv4Addr, group_b: Ipv4Addr) -> SendConfig {
    let mut config = SendConfig::new(name, 2);
    config.destination = Some(group_a);
    let mut secondary = SecondaryLeg::new(leg_b());
    secondary.destination = Some(group_b);
    config.secondary = Some(secondary);
    config
}

/// Each datagram heard and where it came from, in order of arrival.
type Heard = Vec<(Vec<u8>, SocketAddr)>;

/// What arrives on one group, on loopback.
struct Capture {
    heard: Arc<Mutex<Heard>>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Capture {
    fn start(group: Ipv4Addr, port: u16, interface: Ipv4Addr) -> Option<Capture> {
        let socket = match net::open_receiver(group, port, interface, true) {
            Ok(socket) => socket,
            Err(error) => {
                eprintln!("no multicast on loopback here ({error}): skipped");
                return None;
            }
        };
        let heard = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let (heard, stop) = (heard.clone(), stop.clone());
            std::thread::spawn(move || {
                let mut buf = [0u8; 2048];
                while !stop.load(Ordering::Relaxed) {
                    if let Ok((length, from)) = socket.recv_from(&mut buf) {
                        heard.lock().unwrap().push((buf[..length].to_vec(), from));
                    }
                }
            })
        };
        Some(Capture {
            heard,
            stop,
            thread: Some(thread),
        })
    }

    /// Waits a little for the last packets, then stops and gives what
    /// arrived.
    fn finish(mut self) -> Heard {
        std::thread::sleep(Duration::from_millis(100));
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        std::mem::take(&mut *self.heard.lock().unwrap())
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn sequence(packet: &[u8]) -> u16 {
    u16::from_be_bytes([packet[2], packet[3]])
}

#[test]
fn both_legs_carry_byte_identical_datagrams() {
    let (group_a, group_b) = (
        Ipv4Addr::new(239, 69, 253, 1),
        Ipv4Addr::new(239, 69, 253, 2),
    );
    let Some(capture_a) = Capture::start(group_a, 5004, LEG_A) else {
        return;
    };
    let Some(capture_b) = Capture::start(group_b, 5004, leg_b()) else {
        return;
    };
    let mut session = SendSession::open(
        LEG_A,
        two_legs("two legs identical", group_a, group_b),
        None,
        free_running(),
    )
    .expect("a two-leg session opens on loopback");
    assert_eq!(session.leg_count(), 2);
    let mut tone = Tone::new(1000.0, -20.0, 48_000, 2);
    let mut packets = 0;
    while packets < 500 {
        let sent = session.send_next(&mut tone);
        assert!(!sent.failed, "{sent:?}");
        packets += !sent.resynced as u32;
    }
    assert_eq!(session.sent(), 500);
    assert_eq!((session.leg_sent(0), session.leg_sent(1)), (500, 500));
    assert_eq!((session.leg_failed(0), session.leg_failed(1)), (0, 0));

    let (a, b) = (capture_a.finish(), capture_b.finish());
    assert_eq!(a.len(), 500, "leg A heard {} of 500", a.len());
    assert_eq!(b.len(), 500, "leg B heard {} of 500", b.len());
    let first = sequence(&a[0].0);
    for (n, ((packet_a, from_a), (packet_b, from_b))) in a.iter().zip(&b).enumerate() {
        // Sequence, timestamp, SSRC and every payload byte: the whole
        // datagram, header and payload, is the same.
        assert_eq!(packet_a, packet_b, "packet {n} differs between the legs");
        assert_eq!(
            sequence(packet_a),
            first.wrapping_add(n as u16),
            "packet {n}"
        );
        assert_eq!(from_a.ip(), std::net::IpAddr::V4(LEG_A));
        assert_eq!(from_b.ip(), std::net::IpAddr::V4(leg_b()));
    }
}

#[test]
fn the_announcement_is_one_dup_group_of_two_legs_sent_and_withdrawn_on_both() {
    let (group_a, group_b) = (
        Ipv4Addr::new(239, 69, 253, 3),
        Ipv4Addr::new(239, 69, 253, 4),
    );
    let name = "two legs announced";
    let Some(capture) = Capture::start(sap::MULTICAST, sap::PORT, LEG_A) else {
        return;
    };
    let mut session = SendSession::open(
        LEG_A,
        two_legs(name, group_a, group_b),
        None,
        free_running(),
    )
    .expect("a two-leg session opens on loopback");

    // The description, as the session holds it.
    let described = session
        .duplicates()
        .expect("a two-leg session is a DUP pair")
        .clone();
    let parsed = Sdp::parse(&described.to_sdp()).expect("the description parses");
    let groups = parsed.duplicates();
    assert_eq!(groups.len(), 1, "{groups:?}");
    let pair = groups[0].as_ref().expect("the DUP group reads back");
    assert_eq!(pair, &described);
    assert_eq!(pair.mids(), ["primary", "secondary"]);
    let legs = pair.streams();
    assert_eq!(legs.len(), 2);
    assert_eq!(
        (legs[0].destination, legs[1].destination),
        (group_a, group_b)
    );
    assert_eq!(
        (legs[0].source, legs[1].source),
        (Some(LEG_A), Some(leg_b()))
    );
    assert_eq!((legs[0].port, legs[1].port), (5004, 5004));
    // One session, named from the first leg's address.
    assert_eq!((legs[0].origin, legs[1].origin), (LEG_A, LEG_A));
    assert_eq!(session.stream(), &legs[0]);

    let mut tone = Tone::new(1000.0, -20.0, 48_000, 2);
    for _ in 0..5 {
        session.send_next(&mut tone);
    }
    session.withdraw();
    let heard = capture.finish();
    let ours = |deletion: bool| -> Vec<(Vec<u8>, SocketAddr)> {
        heard
            .iter()
            .filter(|(packet, _)| {
                SapPacket::parse(packet).is_ok_and(|sap| {
                    sap.deletion == deletion && sap.payload.contains(&format!("s={name}\r\n"))
                })
            })
            .cloned()
            .collect()
    };
    let announcements = ours(false);
    let withdrawals = ours(true);
    for (what, packets, each) in [
        ("announcement", &announcements, 1),
        ("withdrawal", &withdrawals, 3),
    ] {
        let from = |leg: Ipv4Addr| {
            packets
                .iter()
                .filter(|(_, from)| from.ip() == std::net::IpAddr::V4(leg))
                .count()
        };
        if leg_b() != LEG_A {
            assert_eq!((from(LEG_A), from(leg_b())), (each, each), "{what}s");
        } else {
            assert_eq!(packets.len(), 2 * each, "{what}s");
        }
        // The same packet on both legs, the SAP origin included.
        assert!(
            packets.windows(2).all(|w| w[0].0 == w[1].0),
            "{what}s differ"
        );
    }
    let sap = SapPacket::parse(&announcements[0].0).unwrap();
    assert_eq!(sap.origin, std::net::IpAddr::V4(LEG_A));
    let announced = Sdp::parse(sap.payload).unwrap().duplicates();
    assert_eq!(announced.len(), 1);
    assert_eq!(announced[0].as_ref().unwrap(), &described);
}

/// The lateness the existing send tests allow a packet after a
/// disturbance (`sessions.rs`, a stall rejoined): 50 ms. A packet later
/// than 100 ms would be a resync, which no packet here may be.
const LATE_TOLERANCE_NS: i64 = 50_000_000;

/// What a run with one leg failing saw.
struct Run {
    /// The largest lateness of a packet before and during the failure.
    worst_before: i64,
    worst_during: i64,
    /// From the first packet's send to the last's.
    elapsed_ns: i64,
    /// Announcements made by the packet that found the failed leg back.
    announced_at_back: u64,
}

/// Sends `packets` packets; from packet `from`, `fail` makes `leg`'s
/// sends fail for `failing` packets. Every packet must leave on the other
/// leg, on time.
fn send_with_one_leg_failing(
    session: &mut SendSession,
    leg: usize,
    packets: u32,
    from: u32,
    failing: u32,
    fail: impl Fn(&mut SendSession, usize, u32),
) -> Run {
    let mut tone = Tone::new(1000.0, -20.0, 48_000, 2);
    let (mut worst_before, mut worst_during) = (0i64, 0i64);
    let (mut first, mut last) = (0i64, 0i64);
    let mut announced_at_back = 0;
    let mut n = 0;
    while n < packets {
        if n == from {
            fail(session, leg, failing);
        }
        let announced = session.announced();
        let sent = session.send_next(&mut tone);
        if sent.resynced {
            assert!(n == 0, "packet {n} resynced");
            continue;
        }
        let now = net::local_now_ns();
        if n == 0 {
            first = now;
        }
        last = now;
        assert!(!sent.failed, "packet {n}: the other leg sent it: {sent:?}");
        assert!(
            sent.late_ns < LATE_TOLERANCE_NS,
            "packet {n} left {} ms late",
            sent.late_ns as f64 / 1e6
        );
        assert!(!session.interface_away(), "one leg away is not the session");
        if (from..from + failing).contains(&n) {
            worst_during = worst_during.max(sent.late_ns);
        } else if n < from {
            worst_before = worst_before.max(sent.late_ns);
        } else if n == from + failing {
            announced_at_back = session.announced() - announced;
        }
        assert!(
            !session.leg_away(1 - leg),
            "packet {n}: the other leg is not away"
        );
        n += 1;
    }
    Run {
        worst_before,
        worst_during,
        elapsed_ns: last - first,
        announced_at_back,
    }
}

/// Checks that `heard` is `count` packets of consecutive sequence numbers
/// but for a gap of `gap` packets after the first `before`, each RTP
/// timestamp 48 frames on per sequence number: the media clock regular
/// across the other leg's failure.
fn check_heard(heard: &[(Vec<u8>, SocketAddr)], count: usize, before: usize, gap: u16, leg: &str) {
    assert_eq!(heard.len(), count, "leg {leg} heard {}", heard.len());
    let timestamp = |p: &[u8]| u32::from_be_bytes([p[4], p[5], p[6], p[7]]);
    for (n, pair) in heard.windows(2).enumerate() {
        let step = sequence(&pair[1].0).wrapping_sub(sequence(&pair[0].0));
        let expected = if n + 1 == before { gap + 1 } else { 1 };
        assert_eq!(step, expected, "leg {leg}, after packet {n}");
        assert_eq!(
            timestamp(&pair[1].0).wrapping_sub(timestamp(&pair[0].0)),
            48 * u32::from(step),
            "leg {leg}, after packet {n}"
        );
    }
}

/// The announcements of the stream named `name` heard from `from`.
fn announcements_from(heard: &[(Vec<u8>, SocketAddr)], name: &str, from: Ipv4Addr) -> usize {
    heard
        .iter()
        .filter(|(packet, source)| {
            source.ip() == std::net::IpAddr::V4(from)
                && SapPacket::parse(packet).is_ok_and(|sap| {
                    !sap.deletion && sap.payload.contains(&format!("s={name}\r\n"))
                })
        })
        .count()
}

#[test]
fn one_leg_failing_never_stops_the_other_and_is_counted_on_its_own_leg() {
    for failing_leg in [1usize, 0] {
        let (group_a, group_b) = if failing_leg == 1 {
            (
                Ipv4Addr::new(239, 69, 253, 5),
                Ipv4Addr::new(239, 69, 253, 6),
            )
        } else {
            (
                Ipv4Addr::new(239, 69, 253, 7),
                Ipv4Addr::new(239, 69, 253, 8),
            )
        };
        let name = format!("leg {failing_leg} failing");
        let Some(capture_a) = Capture::start(group_a, 5004, LEG_A) else {
            return;
        };
        let Some(capture_b) = Capture::start(group_b, 5004, leg_b()) else {
            return;
        };
        let Some(sap_capture) = Capture::start(sap::MULTICAST, sap::PORT, LEG_A) else {
            return;
        };
        let mut session = SendSession::open(
            LEG_A,
            two_legs(&name, group_a, group_b),
            None,
            free_running(),
        )
        .expect("a two-leg session opens on loopback");
        let run = send_with_one_leg_failing(
            &mut session,
            failing_leg,
            300,
            100,
            100,
            |session, leg, n| session.fail_next_sends_on_leg_for_tests(leg, n),
        );
        eprintln!(
            "leg {failing_leg} failing: worst lateness of the other leg's packets {:.3} ms before, \
             {:.3} ms during; 300 packets in {:.1} ms",
            run.worst_before as f64 / 1e6,
            run.worst_during as f64 / 1e6,
            run.elapsed_ns as f64 / 1e6
        );
        // 299 packet times from the first to the last, within the
        // tolerance a packet is allowed.
        assert!(
            (run.elapsed_ns - 299_000_000).abs() < LATE_TOLERANCE_NS,
            "300 packets took {} ms",
            run.elapsed_ns as f64 / 1e6
        );
        let other = 1 - failing_leg;
        assert_eq!(session.sent(), 300, "every packet left on a leg");
        assert_eq!(session.leg_sent(other), 300);
        assert_eq!(session.leg_failed(other), 0);
        assert_eq!(session.leg_away_packets(other), 0);
        assert_eq!(session.leg_sent(failing_leg), 200);
        assert_eq!(session.leg_failed(failing_leg), 100);
        assert_eq!(session.leg_away_packets(failing_leg), 100);
        assert!(!session.leg_away(failing_leg), "back once its sends work");
        assert!(!session.interface_away());
        // Back, the stream is announced again at once, on both legs.
        assert_eq!(run.announced_at_back, 1, "announced again when back");

        let (a, b) = (capture_a.finish(), capture_b.finish());
        let (good, bad) = if failing_leg == 1 { (&a, &b) } else { (&b, &a) };
        check_heard(good, 300, 300, 0, "that kept sending");
        check_heard(bad, 200, 100, 100, "that failed");
        let saps = sap_capture.finish();
        let failed_from = if failing_leg == 1 { leg_b() } else { LEG_A };
        if leg_b() != LEG_A {
            // The first announcement, then the one when back.
            assert_eq!(announcements_from(&saps, &name, failed_from), 2);
        } else {
            assert_eq!(announcements_from(&saps, &name, LEG_A), 4);
        }
    }
}

/// The system's code for a full send queue on a non-blocking socket, and
/// for no buffer space.
#[cfg(unix)]
const FULL_AND_NO_BUFFERS: [(i32, &str); 2] =
    [(libc::EAGAIN, "EAGAIN"), (libc::ENOBUFS, "ENOBUFS")];
#[cfg(windows)]
const FULL_AND_NO_BUFFERS: [(i32, &str); 2] = [(10035, "WSAEWOULDBLOCK"), (10055, "WSAENOBUFS")];

#[test]
fn a_full_queue_or_no_buffers_on_one_leg_is_counted_there_and_never_retried() {
    for (n, (code, what)) in FULL_AND_NO_BUFFERS.into_iter().enumerate() {
        let (group_a, group_b) = (
            Ipv4Addr::new(239, 69, 253, 11 + 2 * n as u8),
            Ipv4Addr::new(239, 69, 253, 12 + 2 * n as u8),
        );
        let Some(capture_a) = Capture::start(group_a, 5004, LEG_A) else {
            return;
        };
        let Some(capture_b) = Capture::start(group_b, 5004, leg_b()) else {
            return;
        };
        let mut session = SendSession::open(
            LEG_A,
            two_legs(&format!("leg refused {what}"), group_a, group_b),
            None,
            free_running(),
        )
        .expect("a two-leg session opens on loopback");
        // A retry, were there one, would come within the run.
        session.set_reopen_time_scale_for_test(1000);
        let announced = session.announced();
        let run = send_with_one_leg_failing(&mut session, 1, 300, 100, 100, |session, leg, n| {
            session.refuse_next_sends_on_leg_for_tests(leg, n, code)
        });
        eprintln!(
            "{what} on leg 1: worst lateness of leg 0's packets {:.3} ms before, {:.3} ms during",
            run.worst_before as f64 / 1e6,
            run.worst_during as f64 / 1e6
        );
        assert_eq!(
            (session.leg_sent(0), session.leg_failed(0)),
            (300, 0),
            "{what}"
        );
        assert_eq!(
            (session.leg_sent(1), session.leg_failed(1)),
            (200, 100),
            "{what}"
        );
        // Not the interface: never away, never reopened, nothing announced
        // again.
        assert_eq!(session.leg_away_packets(1), 0, "{what}");
        assert_eq!(session.leg_reopen_attempts(1), 0, "{what}");
        assert_eq!(session.away_times(), 0, "{what}");
        assert_eq!(run.announced_at_back, 0, "{what}");
        assert!(session.announced() - announced <= 1, "{what}");
        let (a, b) = (capture_a.finish(), capture_b.finish());
        check_heard(&a, 300, 300, 0, "0");
        check_heard(&b, 200, 100, 100, "1");
    }
}

/// The design's check of the copies over a longer run: 10,000 packets
/// (10 s), every one byte-identical on both legs. Run in CI with the
/// ignored loopback tests.
#[test]
#[ignore = "10 s of sending on loopback; pass --ignored"]
fn ten_thousand_packets_are_byte_identical_on_both_legs() {
    let (group_a, group_b) = (
        Ipv4Addr::new(239, 69, 253, 15),
        Ipv4Addr::new(239, 69, 253, 16),
    );
    let Some(capture_a) = Capture::start(group_a, 5004, LEG_A) else {
        return;
    };
    let Some(capture_b) = Capture::start(group_b, 5004, leg_b()) else {
        return;
    };
    let mut session = SendSession::open(
        LEG_A,
        two_legs("ten thousand identical", group_a, group_b),
        None,
        free_running(),
    )
    .expect("a two-leg session opens on loopback");
    let mut tone = Tone::new(1000.0, -20.0, 48_000, 2);
    while session.sent() < 10_000 {
        assert!(!session.send_next(&mut tone).failed);
    }
    let (a, b) = (capture_a.finish(), capture_b.finish());
    assert_eq!((a.len(), b.len()), (10_000, 10_000));
    let first = sequence(&a[0].0);
    for (n, (packet_a, packet_b)) in a.iter().zip(&b).enumerate() {
        assert_eq!(
            packet_a.0, packet_b.0,
            "packet {n} differs between the legs"
        );
        assert_eq!(sequence(&packet_a.0), first.wrapping_add(n as u16));
    }
}

#[test]
fn a_secondary_leg_alike_in_source_and_destination_is_refused() {
    let group = Ipv4Addr::new(239, 69, 253, 9);
    let mut config = SendConfig::new("two legs alike", 2);
    config.destination = Some(group);
    let mut secondary = SecondaryLeg::new(LEG_A);
    secondary.destination = Some(group);
    config.secondary = Some(secondary);
    match SendSession::open(LEG_A, config, None, free_running()) {
        Err(SendError::Legs(DupError::SameDestinationAndSource { .. })) => {}
        Err(error) => panic!("refused for another reason: {error}"),
        Ok(_) => panic!("two legs alike in source and destination were opened"),
    }
    // The text cites the rule. Both legs on one address and neither
    // given a group: the default group of that address, twice.
    let mut config = SendConfig::new("two legs alike", 2);
    config.secondary = Some(SecondaryLeg::new(LEG_A));
    let error = SendSession::open(LEG_A, config, None, free_running())
        .err()
        .expect("the default group of the same address is the same group");
    assert!(
        error.to_string().contains("ST 2110-10 clause 8.5"),
        "{error}"
    );

    // Another port on the same group and address is not another leg:
    // ST 2110-10 clause 8.5 tells copies apart by address, not port.
    let mut config = SendConfig::new("two legs two ports", 2);
    config.destination = Some(group);
    let mut secondary = SecondaryLeg::new(LEG_A);
    secondary.destination = Some(group);
    secondary.port = Some(5006);
    config.secondary = Some(secondary);
    assert!(matches!(
        SendSession::open(LEG_A, config, None, free_running()),
        Err(SendError::Legs(DupError::SameDestinationAndSource { .. }))
    ));

    // A secondary destination no stream is sent to is refused as the
    // first's would be: 0.0.0.0/8, and the subnet broadcast address of
    // the leg's interface (loopback is a /8 here).
    let broadcast = if cfg!(target_os = "linux") {
        vec![Ipv4Addr::new(127, 255, 255, 255)]
    } else {
        Vec::new()
    };
    for refused in [Ipv4Addr::UNSPECIFIED, Ipv4Addr::new(0, 1, 2, 3)]
        .into_iter()
        .chain(broadcast)
    {
        let mut config = SendConfig::new("two legs refused", 2);
        config.destination = Some(group);
        let mut secondary = SecondaryLeg::new(LEG_A);
        secondary.destination = Some(refused);
        config.secondary = Some(secondary);
        assert!(
            matches!(
                SendSession::open(LEG_A, config, None, free_running()),
                Err(SendError::NotMulticast(to)) if to == refused
            ),
            "{refused} as the secondary destination"
        );
        let mut config = SendConfig::new("one leg refused", 2);
        config.destination = Some(refused);
        assert!(
            matches!(
                SendSession::open(LEG_A, config, None, free_running()),
                Err(SendError::NotMulticast(to)) if to == refused
            ),
            "{refused} as the destination"
        );
    }
}

/// One leg to a group and the other to a unicast address: refused, either
/// way round, and the error says why (SAP could announce one leg only).
#[test]
fn a_multicast_leg_with_a_unicast_leg_is_refused() {
    let group = Ipv4Addr::new(239, 69, 253, 10);
    for (first, second) in [(group, LEG_A), (LEG_A, group)] {
        let mut config = SendConfig::new("mixed legs", 2);
        config.destination = Some(first);
        let mut secondary = SecondaryLeg::new(leg_b());
        secondary.destination = Some(second);
        config.secondary = Some(secondary);
        match SendSession::open(LEG_A, config, None, free_running()) {
            Err(error @ SendError::MixedLegs) => {
                assert!(error.to_string().contains("SAP"), "{error}")
            }
            Err(error) => panic!("refused for another reason: {error}"),
            Ok(_) => panic!("a multicast leg with a unicast leg was opened"),
        }
    }
}

/// Two unicast legs: each leg's packets leave from its own source
/// address (each socket is bound to it, and held to its interface), and
/// as both destinations are routed by one interface here (loopback), the
/// session says so at open. Linux only, for its second loopback address.
/// What loopback cannot show: that on a machine with two cards each
/// leg's packets leave by its own card.
#[cfg(target_os = "linux")]
#[test]
fn two_unicast_legs_send_from_their_own_addresses_and_one_route_is_warned_of() {
    let receive = |address| std::net::UdpSocket::bind((address, 0)).unwrap();
    let (to_a, to_b) = (receive(LEG_A), receive(leg_b()));
    for socket in [&to_a, &to_b] {
        socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
    }
    let port = |socket: &std::net::UdpSocket| socket.local_addr().unwrap().port();
    let mut config = SendConfig::new("two unicast legs", 2);
    config.destination = Some(LEG_A);
    config.port = port(&to_a);
    let mut secondary = SecondaryLeg::new(leg_b());
    secondary.destination = Some(leg_b());
    secondary.port = Some(port(&to_b));
    config.secondary = Some(secondary);
    let mut session = SendSession::open(LEG_A, config, None, free_running())
        .expect("two unicast legs open on loopback");
    assert!(
        session
            .warnings()
            .iter()
            .any(|warning| warning.contains("by one interface")),
        "{:?}",
        session.warnings()
    );
    assert!(
        !session
            .warnings()
            .iter()
            .any(|warning| warning.contains("not held")),
        "{:?}",
        session.warnings()
    );
    let mut tone = Tone::new(1000.0, -20.0, 48_000, 2);
    for _ in 0..10 {
        assert!(!session.send_next(&mut tone).failed);
    }
    let mut buf = [0u8; 2048];
    for (socket, from) in [(&to_a, LEG_A), (&to_b, leg_b())] {
        for _ in 0..10 {
            let (_, source) = socket.recv_from(&mut buf).expect("a packet on each leg");
            assert_eq!(source.ip(), std::net::IpAddr::V4(from));
        }
    }
}

#[test]
fn a_one_leg_session_reports_one_leg() {
    let group = Ipv4Addr::new(239, 69, 253, 10);
    let Some(capture) = Capture::start(group, 5004, LEG_A) else {
        return;
    };
    let mut config = SendConfig::new("one leg", 2);
    config.destination = Some(group);
    assert!(config.secondary.is_none());
    let mut session = SendSession::open(LEG_A, config, None, free_running()).unwrap();
    assert_eq!(session.leg_count(), 1);
    assert!(session.duplicates().is_none());
    let mut tone = Tone::new(1000.0, -20.0, 48_000, 2);
    while session.sent() < 50 {
        session.send_next(&mut tone);
    }
    assert_eq!(session.leg_sent(0), 50);
    // A leg that is not there has sent nothing.
    assert_eq!((session.leg_sent(1), session.leg_failed(1)), (0, 0));
    assert!(!session.leg_away(1));
    assert_eq!(capture.finish().len(), 50);
    // Its description has no group.
    assert!(!session.stream().to_sdp().contains("a=group"));
}
