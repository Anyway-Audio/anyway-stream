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

/// Sends `packets` packets, making `leg`'s sends fail as from a gone
/// interface from packet `from` for `failing` packets; returns the
/// largest lateness of a packet before and during the failure.
fn send_with_one_leg_failing(
    session: &mut SendSession,
    leg: usize,
    packets: u32,
    from: u32,
    failing: u32,
) -> (i64, i64) {
    let mut tone = Tone::new(1000.0, -20.0, 48_000, 2);
    let (mut worst_before, mut worst_during) = (0i64, 0i64);
    let mut n = 0;
    while n < packets {
        if n == from {
            session.fail_next_sends_on_leg_for_tests(leg, failing);
        }
        let sent = session.send_next(&mut tone);
        if sent.resynced {
            assert!(n == 0, "packet {n} resynced");
            continue;
        }
        assert!(!sent.failed, "packet {n}: the other leg sent it: {sent:?}");
        assert!(!session.interface_away(), "one leg away is not the session");
        if (from..from + failing).contains(&n) {
            worst_during = worst_during.max(sent.late_ns);
            if n > from {
                assert!(session.leg_away(leg), "packet {n}: leg {leg} away");
            }
        } else if n < from {
            worst_before = worst_before.max(sent.late_ns);
        }
        assert!(
            !session.leg_away(1 - leg),
            "packet {n}: the other leg is not away"
        );
        n += 1;
    }
    (worst_before, worst_during)
}

/// Checks that `heard` is `count` packets of consecutive sequence numbers
/// but for a gap of `gap` packets after the first `before`.
fn check_heard(heard: &[(Vec<u8>, SocketAddr)], count: usize, before: usize, gap: u16, leg: &str) {
    assert_eq!(heard.len(), count, "leg {leg} heard {}", heard.len());
    for (n, pair) in heard.windows(2).enumerate() {
        let step = sequence(&pair[1].0).wrapping_sub(sequence(&pair[0].0));
        let expected = if n + 1 == before { gap + 1 } else { 1 };
        assert_eq!(step, expected, "leg {leg}, after packet {n}");
    }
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
        let Some(capture_a) = Capture::start(group_a, 5004, LEG_A) else {
            return;
        };
        let Some(capture_b) = Capture::start(group_b, 5004, leg_b()) else {
            return;
        };
        let mut session = SendSession::open(
            LEG_A,
            two_legs("one leg failing", group_a, group_b),
            None,
            free_running(),
        )
        .expect("a two-leg session opens on loopback");
        let (before, during) = send_with_one_leg_failing(&mut session, failing_leg, 300, 100, 100);
        eprintln!(
            "leg {failing_leg} failing: worst lateness of the other leg's packets {:.3} ms before, \
             {:.3} ms during",
            before as f64 / 1e6,
            during as f64 / 1e6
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

        let (a, b) = (capture_a.finish(), capture_b.finish());
        let (good, bad) = if failing_leg == 1 { (&a, &b) } else { (&b, &a) };
        check_heard(good, 300, 300, 0, "that kept sending");
        check_heard(bad, 200, 100, 100, "that failed");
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

    // Another port on the same group and address is a different leg.
    let mut config = SendConfig::new("two legs two ports", 2);
    config.destination = Some(group);
    let mut secondary = SecondaryLeg::new(LEG_A);
    secondary.destination = Some(group);
    secondary.port = Some(5006);
    config.secondary = Some(secondary);
    let session = SendSession::open(LEG_A, config, None, free_running()).expect("opens");
    let legs = session.duplicates().unwrap().streams();
    assert_eq!((legs[0].port, legs[1].port), (5004, 5006));

    // A secondary destination that is not multicast is refused as the
    // first's would be.
    let mut config = SendConfig::new("two legs unicast", 2);
    config.destination = Some(group);
    let mut secondary = SecondaryLeg::new(LEG_A);
    secondary.destination = Some(Ipv4Addr::new(192, 0, 2, 1));
    config.secondary = Some(secondary);
    assert!(matches!(
        SendSession::open(LEG_A, config, None, free_running()),
        Err(SendError::NotMulticast(_))
    ));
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
