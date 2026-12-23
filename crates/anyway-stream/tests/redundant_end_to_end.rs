// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! SMPTE ST 2022-7 end to end, on loopback only: the library's own
//! two-leg sender (`SendSession` with a second leg) and its two-leg
//! receiver (`ReceiveSession::start_redundant`), the legs read from the
//! sender's own description (`a=group:DUP`), as `anyway receive` reads
//! them.
//!
//! The sender's legs are two groups sent from 127.0.0.1 (and, on Linux,
//! the second from 127.0.0.2), with a time to live of 0: nothing leaves
//! the machine. One leg's network losing packets is the test hook
//! `SendSession::drop_next_packets_on_leg_for_tests`, which leaves the
//! other leg alone. The audio is a pattern keyed on each frame's
//! timestamp, so every frame read back from the receiver's ring is
//! checked exactly against what was sent.
//!
//! What is read 20 ms after it was sent is there only if the machine ran the
//! threads in time: a run in which one waited longer for a processor and that
//! fails is not judged ([`anyway_stream::judged`]).
//!
//! `cargo test -p anyway-stream --features test-hooks --test redundant_end_to_end`

use std::net::Ipv4Addr;
use std::time::{Duration, Instant};

use anyway_stream::anchor::ReceiveEvent;
use anyway_stream::clock::{ClockModel, MediaClock};
use anyway_stream::judged::judged;
use anyway_stream::net;
use anyway_stream::proto::sdp::Sdp;
use anyway_stream::receive_session::{
    Leg, ReceiveClock, ReceiveOptions, ReceiveSession, ReceiverClass, RedundancyOptions,
    StreamDescription,
};
use anyway_stream::send_session::{PacketSource, SecondaryLeg, SendConfig, SendSession};

const CHANNELS: usize = 2;
const LEG_A: Ipv4Addr = Ipv4Addr::LOCALHOST;

/// The second leg's address: another loopback address where the system
/// has one (Linux), else the first's.
fn leg_b() -> Ipv4Addr {
    if cfg!(target_os = "linux") {
        Ipv4Addr::new(127, 0, 0, 2)
    } else {
        Ipv4Addr::LOCALHOST
    }
}

/// The sample sent for the frame stamped `timestamp`, on `channel`: never
/// zero (a frame never written reads as zero), and exact in 24 bits.
fn sample(timestamp: u32, channel: usize) -> f32 {
    ((timestamp as usize + channel) % 4000 + 1) as f32 / 8192.0
}

/// Audio keyed on each frame's timestamp, and the timestamp of each
/// packet's first frame, in order.
struct Pattern {
    sent: Vec<u32>,
}

impl PacketSource for Pattern {
    fn fill(
        &mut self,
        frame: i64,
        _model: &ClockModel,
        media: &MediaClock,
        samples: &mut [f32],
    ) -> i64 {
        let first = media.timestamp(frame);
        for (k, out) in samples.iter_mut().enumerate() {
            let timestamp = first.wrapping_add((k / CHANNELS) as u32);
            *out = sample(timestamp, k % CHANNELS);
        }
        self.sent.push(first);
        frame
    }
}

/// Whether multicast works on loopback here; said when not.
fn loopback_multicast() -> bool {
    let group = Ipv4Addr::new(239, 69, 251, 250);
    let Ok(listener) = net::open_receiver(group, 0, LEG_A, true) else {
        eprintln!("no multicast on loopback here: skipped");
        return false;
    };
    let Ok(port) = listener.local_addr().map(|address| address.port()) else {
        return false;
    };
    let Ok(sender) = net::open_sender(LEG_A, 0, 0) else {
        return false;
    };
    let _ = listener.set_read_timeout(Some(Duration::from_millis(50)));
    let mut buf = [0u8; 16];
    let until = Instant::now() + Duration::from_secs(1);
    while Instant::now() < until {
        let _ = sender.send_to(b"probe", (group, port));
        if listener.recv(&mut buf).is_ok_and(|length| length == 5) {
            return true;
        }
    }
    eprintln!("no multicast on loopback here: skipped");
    false
}

/// What each leg loses, by packet index: leg A's and leg B's.
struct Losses {
    a: Box<dyn Fn(u32) -> bool>,
    b: Box<dyn Fn(u32) -> bool>,
}

struct Run {
    receive: ReceiveSession,
    /// Packets whose audio read back was not what was sent.
    wrong: Vec<u32>,
    sent: u64,
}

/// Sends `n` packets of 1 ms on two legs to `groups`, each leg losing
/// what `losses` says, and receives them on both legs from the sender's
/// own description, as Class A. Each packet's audio is read back from
/// the receiver's ring 20 ms (Class A's network allowance) after it was
/// sent, and checked frame by frame.
fn run(groups: [Ipv4Addr; 2], n: u32, losses: Losses) -> Option<Run> {
    let mut config = SendConfig::new("end to end pair", CHANNELS as u16);
    config.destination = Some(groups[0]);
    let mut secondary = SecondaryLeg::new(leg_b());
    secondary.destination = Some(groups[1]);
    config.secondary = Some(secondary);
    let model = ClockModel::fixed(net::local_now_ns(), 1_797_000_000_000_000_000);
    let mut send = SendSession::open(LEG_A, config, None, model).ok()?;
    assert_eq!(send.leg_count(), 2);

    // The legs as the receiving command reads them: the description's
    // DUP group, each leg with its own section's sources, both on the
    // loopback interface.
    let sdp = Sdp::parse(send.description()).expect("the sender's description parses");
    let pair = sdp
        .duplicates()
        .into_iter()
        .next()
        .expect("the description holds a DUP group")
        .expect("a DUP group of two legs");
    assert_eq!(pair.mids(), ["primary", "secondary"]);
    let legs: Vec<Leg> = pair
        .streams()
        .iter()
        .map(|stream| Leg::from_sdp(LEG_A, &sdp, stream))
        .collect();
    let receive = match ReceiveSession::start_redundant(
        &legs,
        ReceiveClock::Ptp(None),
        ReceiveOptions::default(),
        RedundancyOptions::new(ReceiverClass::A),
        StreamDescription::from_sdp(&sdp, &pair.streams()[0]).sources(Vec::new()),
    ) {
        Ok(session) => session,
        Err(error) => {
            eprintln!("cannot receive on loopback here ({error}): skipped");
            return None;
        }
    };
    let mut reader = receive.reader();
    // The groups joined before the first packet.
    std::thread::sleep(Duration::from_millis(200));

    let behind = Duration::from_millis(20);
    let frames = send.stream().frames_per_packet;
    let mut source = Pattern { sent: Vec::new() };
    let mut wrong = Vec::new();
    let mut out = vec![0f32; frames as usize * CHANNELS];
    let mut check = |sent: &[u32], i: usize, wrong: &mut Vec<u32>| {
        let timestamp = sent[i];
        reader.mark_played(timestamp.wrapping_add(frames));
        reader.read(timestamp, &mut out);
        let want: Vec<f32> = (0..out.len())
            .map(|k| sample(timestamp.wrapping_add((k / CHANNELS) as u32), k % CHANNELS))
            .collect();
        if out != want {
            wrong.push(i as u32);
        }
    };
    // When each packet was sent, and the next one to read. By time, not by
    // packets: a sender that catches up sends 20 packets in a millisecond.
    let mut sent_at: Vec<Instant> = Vec::new();
    let mut next = 0;
    let mut index = 0u32;
    while index < n {
        // Set before the packet is made: this packet is lost on a leg.
        send.drop_next_packets_on_leg_for_tests(0, u32::from((losses.a)(index)));
        send.drop_next_packets_on_leg_for_tests(1, u32::from((losses.b)(index)));
        let sent = send.send_next(&mut source);
        if sent.resynced {
            continue;
        }
        assert!(!sent.failed, "{sent:?}");
        index += 1;
        sent_at.push(Instant::now());
        assert_eq!(sent_at.len(), source.sent.len());
        while sent_at.get(next).is_some_and(|at| at.elapsed() >= behind) {
            check(&source.sent, next, &mut wrong);
            next += 1;
        }
    }
    std::thread::sleep(behind + Duration::from_millis(5));
    for i in next..source.sent.len() {
        check(&source.sent, i, &mut wrong);
    }
    // A machine that did not run the receive thread for a moment can
    // leave a packet in flight when it is read; never a lost one (judged
    // by the counts below).
    Some(Run {
        receive,
        wrong,
        sent: send.sent(),
    })
}

/// A run must play every packet: none lost, and at most a few read
/// before they were stored (counted late, never lost).
fn played_every_packet(run: &Run) {
    let counts = run.receive.counts();
    assert_eq!(counts.packets, run.sent, "{counts:?}");
    assert_eq!(counts.lost, 0, "{counts:?}");
    assert!(
        run.wrong.len() <= 5 && counts.late >= run.wrong.len() as u64,
        "audio wrong at {:?}: {counts:?}",
        run.wrong
    );
    if !run.wrong.is_empty() {
        println!(
            "measured: {} packet(s) not yet stored when read: {:?}",
            run.wrong.len(),
            run.wrong
        );
    }
}

/// Every other packet lost on one leg, the rest on the other: half of
/// each leg's packets gone, and not one of the stream's.
#[test]
fn alternate_packets_lost_on_each_leg_play_every_packet() {
    judged(alternate_packets_lost);
}

fn alternate_packets_lost() {
    if !loopback_multicast() {
        return;
    }
    let groups = [
        Ipv4Addr::new(239, 69, 251, 1),
        Ipv4Addr::new(239, 69, 251, 2),
    ];
    let n = 2000;
    let Some(run) = run(
        groups,
        n,
        Losses {
            a: Box::new(|i| i % 2 == 0),
            b: Box::new(|i| i % 2 == 1),
        },
    ) else {
        return;
    };
    played_every_packet(&run);
    let a = run.receive.leg_counts(0).unwrap();
    let b = run.receive.leg_counts(1).unwrap();
    println!(
        "measured: {n} packets; leg A {} taken, {} lost; leg B {} taken, {} lost; stream lost {}",
        a.packets,
        a.lost,
        b.packets,
        b.lost,
        run.receive.counts().lost
    );
    assert_eq!((a.packets, b.packets), (n as u64 / 2, n as u64 / 2));
    // Each leg's first and last packet bound what it can count lost.
    assert_eq!((a.lost, b.lost), (n as u64 / 2 - 1, n as u64 / 2 - 1));
    assert_eq!(a.first + b.first, n as u64);
}

/// Leg B's network fails for a second and comes back, then leg A's: the
/// stream plays every packet throughout, each leg's silence is its own,
/// and protection is said lost and restored each time.
#[test]
fn either_leg_failing_and_coming_back_plays_every_packet() {
    judged(either_leg_failing);
}

fn either_leg_failing() {
    if !loopback_multicast() {
        return;
    }
    let groups = [
        Ipv4Addr::new(239, 69, 251, 3),
        Ipv4Addr::new(239, 69, 251, 4),
    ];
    let n = 3500;
    let Some(run) = run(
        groups,
        n,
        Losses {
            a: Box::new(|i| (2000..3000).contains(&i)),
            b: Box::new(|i| (500..1500).contains(&i)),
        },
    ) else {
        return;
    };
    played_every_packet(&run);
    let a = run.receive.leg_counts(0).unwrap();
    let b = run.receive.leg_counts(1).unwrap();
    println!(
        "measured: {n} packets; leg A silent {} lost {}; leg B silent {} lost {}; stream lost {}",
        a.silent,
        a.lost,
        b.silent,
        b.lost,
        run.receive.counts().lost
    );
    assert_eq!((a.silent, b.silent), (1000, 1000), "{a:?} {b:?}");
    assert_eq!((a.lost, b.lost), (0, 0), "{a:?} {b:?}");
    let mut cursor = 0;
    let said: Vec<ReceiveEvent> = run
        .receive
        .events(&mut cursor)
        .into_iter()
        .filter(|e| {
            matches!(
                e,
                ReceiveEvent::LegSilent { .. }
                    | ReceiveEvent::LegBack { .. }
                    | ReceiveEvent::ProtectionLost { .. }
                    | ReceiveEvent::ProtectionRestored
                    | ReceiveEvent::SenderRestarted { .. }
                    | ReceiveEvent::InterfaceGone
            )
        })
        .collect();
    assert!(
        matches!(
            said.as_slice(),
            [
                ReceiveEvent::LegSilent { leg: 1 },
                ReceiveEvent::ProtectionLost { leg: 1, .. },
                ReceiveEvent::LegBack { leg: 1, .. },
                ReceiveEvent::ProtectionRestored,
                ReceiveEvent::LegSilent { leg: 0 },
                ReceiveEvent::ProtectionLost { leg: 0, .. },
                ReceiveEvent::LegBack { leg: 0, .. },
                ReceiveEvent::ProtectionRestored,
            ]
        ),
        "{said:#?}"
    );
    assert!(run.receive.protected());
}
