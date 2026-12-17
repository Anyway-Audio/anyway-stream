// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! A stream received on two legs (SMPTE ST 2022-7), on loopback only.
//!
//! The sender is scripted here: each packet is made once and sent to two
//! groups on the loopback interface, with a time to live of 0, so nothing
//! leaves the machine. Leg A's copy of packet `i` goes at `i` ms, leg B's
//! a fixed number of milliseconds later; packets dropped on a leg are
//! simply not sent there. So loss, the delay between the legs and cuts
//! are exact. The session merges the two into one stream, and the tests
//! read back what its ring holds, sample by sample, against what was sent.
//!
//! Where a leg's interface must go away the legs are on two loopback
//! addresses (Linux only: the whole of 127.0.0.0/8 is the loopback
//! interface's there), and the hook `paradiso::link::set_away_for_test`
//! takes one away. The hook is the whole process's, so the tests here
//! take turns.
//!
//! `cargo test -p paradiso --features test-hooks --test redundant_receive`

use std::collections::HashSet;
use std::net::{Ipv4Addr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use paradiso::anchor::{LegDisagreement, ProtectionLoss, ReceiveEvent};
use paradiso::link;
use paradiso::net;
use paradiso::proto::pcm::Encoding;
use paradiso::proto::sdp::{RefClock, StreamInfo};
use paradiso::receive_session::{
    Leg, ReceiveClock, ReceiveOptions, ReceiveSession, ReceiverClass, RedundancyOptions,
    StreamDescription,
};
use paradiso::sender::Packetizer;

const RATE: u32 = 48_000;
const FRAMES: u32 = 48;
const CHANNELS: usize = 2;
const PT: u8 = 97;
const PORT: u16 = 5004;
const SSRC: u32 = 0x2022_0007;

fn one_at_a_time() -> MutexGuard<'static, ()> {
    static TURN: Mutex<()> = Mutex::new(());
    TURN.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn loopback_multicast() -> bool {
    let group = Ipv4Addr::new(239, 69, 252, 250);
    let Ok(listener) = net::open_receiver(group, 0, Ipv4Addr::LOCALHOST, true) else {
        return false;
    };
    let Ok(port) = listener.local_addr().map(|address| address.port()) else {
        return false;
    };
    let Ok(sender) = net::open_sender(Ipv4Addr::LOCALHOST, 0, 0) else {
        return false;
    };
    let mut buf = [0u8; 16];
    let until = Instant::now() + Duration::from_secs(1);
    while Instant::now() < until {
        let _ = sender.send_to(b"probe", (group, port));
        if listener.recv(&mut buf).is_ok_and(|length| length == 5) {
            return true;
        }
    }
    false
}

fn stream(name: &str, group: Ipv4Addr) -> StreamInfo {
    StreamInfo {
        name: name.to_string(),
        origin: Ipv4Addr::LOCALHOST,
        session_id: 1,
        session_version: 1,
        destination: group,
        port: PORT,
        ttl: 0,
        payload_type: PT,
        encoding: Encoding::L24,
        sample_rate: RATE,
        channels: CHANNELS as u16,
        frames_per_packet: FRAMES,
        ref_clock: RefClock::Local,
        media_clock_offset: Some(0),
        source: None,
    }
}

/// The audio of packet `i`: never zero (a frame never written reads as
/// zero), and exact in 24 bits.
fn samples(i: u32) -> Vec<f32> {
    (0..FRAMES as usize * CHANNELS)
        .map(|j| 0.25 + ((i as usize * 7 + j) % 512) as f32 / 4096.0)
        .collect()
}

fn packets(n: u32, ssrc: u32) -> Vec<Vec<u8>> {
    let mut packetizer = Packetizer::new(PT, Encoding::L24, CHANNELS, ssrc, 1000);
    (0..n)
        .map(|i| {
            let mut out = Vec::new();
            packetizer.packet(i * FRAMES, &samples(i), &mut out);
            out
        })
        .collect()
}

/// Which copies go out.
struct Script {
    n: u32,
    /// Leg B's copies go this many milliseconds after leg A's.
    b_behind_ms: u32,
    drop_a: HashSet<u32>,
    drop_b: HashSet<u32>,
    /// Leg B's packets carry this SSRC.
    b_ssrc: u32,
}

impl Script {
    fn new(n: u32, b_behind_ms: u32) -> Script {
        Script {
            n,
            b_behind_ms,
            drop_a: HashSet::new(),
            drop_b: HashSet::new(),
            b_ssrc: SSRC,
        }
    }
}

/// Two legs, A and B, to two groups.
struct Pair {
    session: ReceiveSession,
    groups: [Ipv4Addr; 2],
    socket: UdpSocket,
    cursor: u64,
    events: Vec<ReceiveEvent>,
}

impl Pair {
    /// Receives on `interfaces`; `None` (said) where this machine cannot.
    fn start(groups: [Ipv4Addr; 2], interfaces: [Ipv4Addr; 2]) -> Option<Pair> {
        let a = stream("pair", groups[0]);
        let b = stream("pair", groups[1]);
        let session = match ReceiveSession::start_redundant(
            &[Leg::new(interfaces[0], &a), Leg::new(interfaces[1], &b)],
            ReceiveClock::Ptp(None),
            ReceiveOptions::default(),
            RedundancyOptions::new(ReceiverClass::A),
            StreamDescription::of(&a),
        ) {
            Ok(session) => session,
            Err(error) => {
                eprintln!("cannot receive on loopback here ({error}): skipped");
                return None;
            }
        };
        let socket = net::open_sender(Ipv4Addr::LOCALHOST, 0, 0).ok()?;
        Some(Pair {
            session,
            groups,
            socket,
            cursor: 0,
            events: Vec::new(),
        })
    }

    /// Sends `script`, paced at a packet a millisecond. `b_on` (read at
    /// each tick) says whether leg B is sent at all. Checks, as it goes,
    /// that the ring holds every packet sent 300 ms or more before.
    fn send(&mut self, script: &Script, b_on: &AtomicBool) {
        let a = packets(script.n, SSRC);
        let b = if script.b_ssrc == SSRC {
            a.clone()
        } else {
            packets(script.n, script.b_ssrc)
        };
        let start = Instant::now();
        let mut checked = 0;
        for tick in 0..script.n + script.b_behind_ms {
            let due = start + Duration::from_millis(tick as u64);
            while Instant::now() < due {
                std::thread::sleep(Duration::from_micros(200));
            }
            if tick < script.n && !script.drop_a.contains(&tick) {
                let _ = self
                    .socket
                    .send_to(&a[tick as usize], (self.groups[0], PORT));
            }
            if let Some(i) = tick.checked_sub(script.b_behind_ms) {
                if i < script.n && !script.drop_b.contains(&i) && b_on.load(Ordering::Relaxed) {
                    let _ = self.socket.send_to(&b[i as usize], (self.groups[1], PORT));
                }
            }
            if tick >= checked + 300 && script.b_ssrc == SSRC {
                self.check_ring(checked, tick - 300, script);
                checked = tick - 300;
            }
        }
        std::thread::sleep(Duration::from_millis(300));
        if script.b_ssrc == SSRC {
            self.check_ring(checked, script.n, script);
        }
    }

    /// Every packet in `from..to` that either leg carried is in the ring,
    /// sample for sample.
    fn check_ring(&self, from: u32, to: u32, script: &Script) {
        let mut reader = self.session.reader();
        let mut out = vec![0.0f32; FRAMES as usize * CHANNELS];
        for i in from..to {
            if script.drop_a.contains(&i) && script.drop_b.contains(&i) {
                continue;
            }
            reader.read(i * FRAMES, &mut out);
            assert_eq!(out, samples(i), "packet {i} is not in the ring as sent");
        }
    }

    fn take_events(&mut self) -> &[ReceiveEvent] {
        let new = self.session.events(&mut self.cursor);
        self.events.extend(new);
        &self.events
    }

    /// The events about the legs and protection, in order.
    fn leg_events(&mut self) -> Vec<ReceiveEvent> {
        self.take_events()
            .iter()
            .filter(|e| {
                matches!(
                    e,
                    ReceiveEvent::LegSilent { .. }
                        | ReceiveEvent::LegBack { .. }
                        | ReceiveEvent::LegTooLate { .. }
                        | ReceiveEvent::LegsDisagree { .. }
                        | ReceiveEvent::LegPayloadDiffers { .. }
                        | ReceiveEvent::LegInterfaceGone { .. }
                        | ReceiveEvent::LegInterfaceBack { .. }
                        | ReceiveEvent::ProtectionLost { .. }
                        | ReceiveEvent::ProtectionRestored
                        | ReceiveEvent::InterfaceGone
                        | ReceiveEvent::InterfaceBack { .. }
                )
            })
            .cloned()
            .collect()
    }

    /// Waits up to `seconds` for an event `wanted` picks out.
    fn wait_for(&mut self, seconds: u64, wanted: impl Fn(&ReceiveEvent) -> bool) -> bool {
        let until = Instant::now() + Duration::from_secs(seconds);
        while Instant::now() < until {
            if self.take_events().iter().any(&wanted) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }
}

fn group(n: u8) -> Ipv4Addr {
    Ipv4Addr::new(239, 69, 252, n)
}

fn every(n: u32, period: u32, at: u32) -> HashSet<u32> {
    (0..n).filter(|i| i % period == at).collect()
}

#[test]
fn identical_legs_play_each_packet_once() {
    let _turn = one_at_a_time();
    if !loopback_multicast() {
        eprintln!("no multicast on loopback here: skipped");
        return;
    }
    let lo = Ipv4Addr::LOCALHOST;
    let Some(mut pair) = Pair::start([group(1), group(2)], [lo, lo]) else {
        return;
    };
    let script = Script::new(1000, 2);
    pair.send(&script, &AtomicBool::new(true));
    let counts = pair.session.counts();
    let (a, b) = (
        pair.session.leg_counts(0).unwrap(),
        pair.session.leg_counts(1).unwrap(),
    );
    assert_eq!(counts.packets, 1000, "{counts:?}");
    assert_eq!(
        (
            counts.lost,
            counts.duplicates,
            counts.late,
            counts.restarts()
        ),
        (0, 0, 0, 0),
        "{counts:?}"
    );
    assert_eq!((a.packets, b.packets), (1000, 1000));
    assert_eq!(a.first + b.first, 1000, "one copy of each played");
    assert_eq!(a.copies + b.copies, 1000, "the other dropped");
    assert_eq!((a.lost, b.lost, a.only_here, b.only_here), (0, 0, 0, 0));
    assert_eq!(pair.leg_events(), [], "nothing to say of two clean legs");
    assert_eq!(pair.session.leg_count(), 2);
}

#[test]
fn a_loss_on_either_leg_is_filled_from_the_other() {
    let _turn = one_at_a_time();
    if !loopback_multicast() {
        eprintln!("no multicast on loopback here: skipped");
        return;
    }
    let lo = Ipv4Addr::LOCALHOST;
    let Some(mut pair) = Pair::start([group(3), group(4)], [lo, lo]) else {
        return;
    };
    // 2 % on each leg, never the same packet; leg B 9 ms behind, inside
    // Class A's 10 ms.
    let n = 2000;
    let mut script = Script::new(n, 9);
    script.drop_a = every(n, 50, 7);
    script.drop_b = every(n, 50, 31);
    let (lost_a, lost_b) = (script.drop_a.len() as u64, script.drop_b.len() as u64);
    pair.send(&script, &AtomicBool::new(true));
    let counts = pair.session.counts();
    assert_eq!(counts.packets, n as u64, "{counts:?}");
    assert_eq!((counts.lost, counts.late), (0, 0), "{counts:?}");
    let (a, b) = (
        pair.session.leg_counts(0).unwrap(),
        pair.session.leg_counts(1).unwrap(),
    );
    assert_eq!((a.lost, b.lost), (lost_a, lost_b));
    // Booked once the stream stopped on both legs.
    assert_eq!((a.only_here, b.only_here), (lost_b, lost_a));
    assert_eq!(a.first + b.first, n as u64);
    // Leg B's lag is the 9 ms it was sent behind.
    assert!(
        (8e6..10e6).contains(&b.lag_ns),
        "leg B's lag {} ns",
        b.lag_ns
    );
    assert_eq!(pair.leg_events(), [], "both legs protected throughout");
}

#[test]
fn a_leg_cut_for_two_seconds_and_back_leaves_no_gap() {
    let _turn = one_at_a_time();
    if !loopback_multicast() {
        eprintln!("no multicast on loopback here: skipped");
        return;
    }
    let lo = Ipv4Addr::LOCALHOST;
    let Some(mut pair) = Pair::start([group(5), group(6)], [lo, lo]) else {
        return;
    };
    let n = 3500;
    let mut script = Script::new(n, 9);
    script.drop_a = (500..2500).collect();
    pair.send(&script, &AtomicBool::new(true));
    let counts = pair.session.counts();
    assert_eq!(counts.packets, n as u64, "{counts:?}");
    assert_eq!(
        (counts.lost, counts.late, counts.restarts(), counts.away),
        (0, 0, 0, 0),
        "{counts:?}"
    );
    let a = pair.session.leg_counts(0).unwrap();
    // The cut is the leg's silence, not its loss.
    assert_eq!((a.lost, a.away, a.silent), (0, 0, 2000), "{a:?}");
    let events = pair.leg_events();
    let silent_ns = match events.as_slice() {
        [ReceiveEvent::LegSilent { leg: 0 }, ReceiveEvent::ProtectionLost {
            leg: 0,
            reason: ProtectionLoss::Silent,
        }, ReceiveEvent::LegBack { leg: 0, silent_ns }, ReceiveEvent::ProtectionRestored] => {
            *silent_ns
        }
        other => panic!("{other:?}"),
    };
    assert!(
        (1_950_000_000..2_200_000_000).contains(&silent_ns),
        "{silent_ns}"
    );
    assert!(!pair
        .take_events()
        .iter()
        .any(|e| matches!(e, ReceiveEvent::SenderRestarted { .. })));
    // Never held.
    assert!(pair.session.anchor().read().playing && !pair.session.anchor().away());
}

#[test]
fn a_leg_later_than_its_class_is_said_and_does_not_protect() {
    let _turn = one_at_a_time();
    if !loopback_multicast() {
        eprintln!("no multicast on loopback here: skipped");
        return;
    }
    let lo = Ipv4Addr::LOCALHOST;
    let Some(mut pair) = Pair::start([group(7), group(8)], [lo, lo]) else {
        return;
    };
    // 15 ms: beyond Class A's 10 ms.
    let mut script = Script::new(1000, 15);
    script.drop_a = every(1000, 100, 50);
    pair.send(&script, &AtomicBool::new(true));
    let events = pair.leg_events();
    assert!(
        matches!(
            events.as_slice(),
            [
                ReceiveEvent::LegTooLate { leg: 1, behind_ns },
                ReceiveEvent::ProtectionLost {
                    leg: 1,
                    reason: ProtectionLoss::TooLate
                },
            ] if (14_000_000..16_000_000).contains(behind_ns)
        ),
        "{events:?}"
    );
    assert!(!pair.session.protected());
    // Still within the ring: its copies still repair.
    assert_eq!(pair.session.counts().lost, 0);
    assert!(pair.session.leg_counts(1).unwrap().beyond_bound > 0);
}

#[test]
fn a_leg_on_another_ssrc_is_said_to_disagree_and_not_played() {
    let _turn = one_at_a_time();
    if !loopback_multicast() {
        eprintln!("no multicast on loopback here: skipped");
        return;
    }
    let lo = Ipv4Addr::LOCALHOST;
    let Some(mut pair) = Pair::start([group(9), group(10)], [lo, lo]) else {
        return;
    };
    let mut script = Script::new(1500, 1);
    script.b_ssrc = SSRC + 1;
    pair.send(&script, &AtomicBool::new(true));
    let counts = pair.session.counts();
    assert_eq!(
        (counts.packets, counts.other_senders, counts.restarts()),
        (1500, 0, 0),
        "{counts:?}"
    );
    let events = pair.leg_events();
    assert!(
        events.contains(&ReceiveEvent::LegsDisagree {
            leg: 1,
            what: LegDisagreement::Ssrc
        }),
        "{events:?}"
    );
    let b = pair.session.leg_counts(1).unwrap();
    assert_eq!(b.first, 0);
    assert!(b.ssrc_differs > 1000, "{b:?}");
}

/// Sends packets 0..`n` on a thread of its own, a packet a millisecond,
/// leg A's to `groups[0]` while `a_on`, leg B's `b_behind_ms` later to
/// `groups[1]` while `b_on`, until `stop`.
fn send_in_background(
    groups: [Ipv4Addr; 2],
    n: u32,
    b_behind_ms: u32,
    on: [Arc<AtomicBool>; 2],
    stop: Arc<AtomicBool>,
) -> std::thread::JoinHandle<()> {
    let socket = net::open_sender(Ipv4Addr::LOCALHOST, 0, 0).unwrap();
    std::thread::spawn(move || {
        let all = packets(n, SSRC);
        let start = Instant::now();
        for tick in 0..n + b_behind_ms {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            while Instant::now() < start + Duration::from_millis(tick as u64) {
                std::thread::sleep(Duration::from_micros(200));
            }
            if tick < n && on[0].load(Ordering::Relaxed) {
                let _ = socket.send_to(&all[tick as usize], (groups[0], PORT));
            }
            match tick.checked_sub(b_behind_ms) {
                Some(i) if i < n && on[1].load(Ordering::Relaxed) => {
                    let _ = socket.send_to(&all[i as usize], (groups[1], PORT));
                }
                _ => {}
            }
        }
    })
}

#[test]
fn one_legs_interface_gone_holds_nothing_and_both_gone_hold() {
    let _turn = one_at_a_time();
    if !cfg!(target_os = "linux") {
        eprintln!("needs a second loopback address (Linux): skipped");
        return;
    }
    if !loopback_multicast() {
        eprintln!("no multicast on loopback here: skipped");
        return;
    }
    let lo = Ipv4Addr::LOCALHOST;
    let leg_b = Ipv4Addr::new(127, 0, 0, 2);
    let Some(mut pair) = Pair::start([group(11), group(12)], [lo, leg_b]) else {
        return;
    };
    // Leg B's interface goes at 0.5 s and B's copies stop with it; they
    // come back once its interface is back. Each change takes up to
    // 2.25 s to be seen (see `paradiso::link`).
    let on = [
        Arc::new(AtomicBool::new(true)),
        Arc::new(AtomicBool::new(true)),
    ];
    let stop = Arc::new(AtomicBool::new(false));
    let sender = send_in_background(pair.groups, 20_000, 9, on.clone(), stop.clone());
    std::thread::sleep(Duration::from_millis(500));
    link::set_away_for_test(leg_b, true);
    on[1].store(false, Ordering::Relaxed);
    let gone = pair.wait_for(5, |e| *e == ReceiveEvent::LegInterfaceGone { leg: 1 });
    std::thread::sleep(Duration::from_millis(200));
    let held = pair.session.anchor().away();
    link::set_away_for_test(leg_b, false);
    assert!(gone, "{:?}", pair.leg_events());
    assert!(!held, "one leg's interface gone holds nothing");
    let back = pair.wait_for(5, |e| {
        matches!(e, ReceiveEvent::LegInterfaceBack { leg: 1, .. })
    });
    assert!(back, "{:?}", pair.leg_events());
    on[1].store(true, Ordering::Relaxed);
    std::thread::sleep(Duration::from_millis(500));
    stop.store(true, Ordering::Relaxed);
    sender.join().unwrap();
    std::thread::sleep(Duration::from_millis(300));
    let events = pair.leg_events();
    let at = |e: &ReceiveEvent| events.iter().position(|x| x == e);
    let silent = at(&ReceiveEvent::LegSilent { leg: 1 }).expect("leg B silent");
    let lost = at(&ReceiveEvent::ProtectionLost {
        leg: 1,
        reason: ProtectionLoss::Silent,
    })
    .expect("protection lost");
    let restored = at(&ReceiveEvent::ProtectionRestored).expect("restored");
    assert!(silent < lost && lost < restored, "{events:?}");
    assert!(
        !events.iter().any(|e| matches!(
            e,
            ReceiveEvent::InterfaceGone | ReceiveEvent::InterfaceBack { .. }
        )),
        "{events:?}"
    );
    let counts = pair.session.counts();
    assert_eq!((counts.lost, counts.away), (0, 0), "{counts:?}");
    let b = pair.session.leg_counts(1).unwrap();
    assert_eq!((b.lost, b.silent), (0, 0), "{b:?}");
    assert!(b.away > 1000, "{b:?}");
    drop(pair);

    // Both legs on one interface: it going holds the stream, as one leg's
    // does, and the gap is the interface's.
    let Some(mut pair) = Pair::start([group(13), group(14)], [lo, lo]) else {
        return;
    };
    let on = [
        Arc::new(AtomicBool::new(true)),
        Arc::new(AtomicBool::new(true)),
    ];
    let stop = Arc::new(AtomicBool::new(false));
    let sender = send_in_background(pair.groups, 20_000, 0, on.clone(), stop.clone());
    std::thread::sleep(Duration::from_millis(500));
    link::set_away_for_test(lo, true);
    for leg in &on {
        leg.store(false, Ordering::Relaxed);
    }
    let gone = pair.wait_for(5, |e| *e == ReceiveEvent::InterfaceGone);
    let held = pair.session.anchor().away();
    link::set_away_for_test(lo, false);
    assert!(gone, "{:?}", pair.leg_events());
    assert!(held, "every leg's interface gone holds");
    let back = pair.wait_for(5, |e| matches!(e, ReceiveEvent::InterfaceBack { .. }));
    assert!(back, "{:?}", pair.leg_events());
    for leg in &on {
        leg.store(true, Ordering::Relaxed);
    }
    std::thread::sleep(Duration::from_millis(500));
    stop.store(true, Ordering::Relaxed);
    sender.join().unwrap();
    std::thread::sleep(Duration::from_millis(300));
    let events = pair.leg_events();
    for leg in 0..2 {
        assert!(
            events.contains(&ReceiveEvent::LegInterfaceGone { leg }),
            "{events:?}"
        );
    }
    // Every leg silent at once is the stream stopping: no leg is said.
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, ReceiveEvent::LegSilent { .. })),
        "{events:?}"
    );
    assert!(!pair.session.anchor().away());
    let counts = pair.session.counts();
    assert_eq!(counts.lost, 0, "{counts:?}");
    assert!(counts.away > 1000, "{counts:?}");
    for leg in 0..2 {
        let c = pair.session.leg_counts(leg).unwrap();
        assert_eq!((c.lost, c.silent), (0, 0), "leg {leg}: {c:?}");
        assert!(c.away > 1000, "leg {leg}: {c:?}");
    }
}

#[test]
fn legs_that_do_not_agree_or_cannot_be_told_apart_are_refused() {
    let lo = Ipv4Addr::LOCALHOST;
    let a = stream("pair", group(20));
    let start = |legs: &[Leg], class: ReceiverClass| {
        ReceiveSession::start_redundant(
            legs,
            ReceiveClock::Ptp(None),
            ReceiveOptions::default(),
            RedundancyOptions::new(class),
            StreamDescription::of(&a),
        )
        .err()
        .map(|e| (e.kind(), e.to_string()))
    };
    let refused = |legs: &[Leg], class, says: &str| {
        let (kind, said) = start(legs, class).expect("refused");
        assert_eq!(kind, std::io::ErrorKind::InvalidInput);
        assert!(said.contains(says), "{said}");
    };
    refused(&[Leg::new(lo, &a)], ReceiverClass::A, "1 legs given");
    let mut other = stream("pair", group(21));
    other.channels = 8;
    refused(
        &[Leg::new(lo, &a), Leg::new(lo, &other)],
        ReceiverClass::A,
        "channels",
    );
    let mut other = stream("pair", group(21));
    other.frames_per_packet = 6;
    refused(
        &[Leg::new(lo, &a), Leg::new(lo, &other)],
        ReceiverClass::A,
        "packet time",
    );
    refused(
        &[Leg::new(lo, &a), Leg::new(lo, &a)],
        ReceiverClass::A,
        "no sources that tell them apart",
    );
    refused(
        &[Leg::new(lo, &a), Leg::new(lo, &stream("pair", group(21)))],
        ReceiverClass::C,
        "not received yet",
    );
}
