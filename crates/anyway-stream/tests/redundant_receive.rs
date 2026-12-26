// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! A stream received on two legs (SMPTE ST 2022-7), on loopback only.
//!
//! The sender is scripted here: each packet is made once and sent on two
//! legs on the loopback interface (two groups with a time to live of 0, or
//! two of the machine's loopback addresses), so nothing leaves the
//! machine. Leg A's copy of packet `i` goes at `i` ms, leg B's a fixed
//! number of milliseconds later; packets dropped on a leg are simply not
//! sent there. So loss, the delay between the legs, reordering and cuts
//! are exact.
//!
//! The session merges the two into one stream, and the test plays it as a
//! player at a fixed offset would: packet `i` is marked played and read
//! back from the ring [`PLAY_BEHIND_MS`] after leg A's copy was sent, the
//! network allowance of Class A (`RedundancyOptions::network_allowance_ms`,
//! 20 ms), and compared sample by sample with what was sent. A copy that
//! comes later than that is too late for the player, and counted `late` by
//! the receiver.
//!
//! Where a leg's interface must go away, or legs are told apart by their
//! addresses, a second loopback address is used (Linux only: the whole of
//! 127.0.0.0/8 is the loopback interface's there), and the hook
//! `anyway_stream::link::set_away_for_test` takes one away. The hook is the
//! whole process's, so the tests here take turns.
//!
//! On a busy machine a thread may wait longer for a processor than the
//! delays here are: a run in which one did is not judged
//! ([`anyway_stream::judged`]).
//!
//! `cargo test -p anyway-stream --features test-hooks --test redundant_receive`

use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyway_stream::anchor::{LegDisagreement, ProtectionLoss, ReceiveEvent, RestartKind};
use anyway_stream::clock::{ClockModel, MediaClock};
use anyway_stream::judged::late_by;
use anyway_stream::link;
use anyway_stream::media_clock::MediaClockKind;
use anyway_stream::net::{self, local_now_ns};
use anyway_stream::playout::LinkOffset;
use anyway_stream::proto::pcm::Encoding;
use anyway_stream::proto::ptp::ClockIdentity;
use anyway_stream::proto::rtp::RtpHeader;
use anyway_stream::proto::sap;
use anyway_stream::proto::sdp::{RefClock, Sdp, StreamInfo};
use anyway_stream::receive_session::{
    Leg, LegState, ReceiveClock, ReceiveOptions, ReceiveSession, ReceiverClass, RedundancyOptions,
    StreamDescription,
};
use anyway_stream::redescribe::DescriptionSource;
use anyway_stream::ring::{ChannelSet, RingReader};
use anyway_stream::sender::Packetizer;
use anyway_stream::stream_clock::SharedStreamClock;

const RATE: u32 = 48_000;
const FRAMES: u32 = 48;
const CHANNELS: usize = 2;
const PT: u8 = 97;
const PORT: u16 = 5004;
const SSRC: u32 = 0x2022_0007;
/// Where the test's player reads, behind leg A's copy: Class A's network
/// allowance.
const PLAY_BEHIND_MS: u32 = 20;
const MS: i64 = 1_000_000;

const LO: Ipv4Addr = Ipv4Addr::LOCALHOST;
const LO2: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 2);

fn one_at_a_time() -> MutexGuard<'static, ()> {
    static TURN: Mutex<()> = Mutex::new(());
    TURN.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Runs `test` alone, and judges it as [`anyway_stream::judged`] does.
fn judged(test: fn()) {
    let _turn = one_at_a_time();
    anyway_stream::judged::judged(test);
}

fn loopback_multicast() -> bool {
    let group = Ipv4Addr::new(239, 69, 252, 250);
    let Ok(listener) = net::open_receiver(group, 0, LO, true) else {
        return false;
    };
    let Ok(port) = listener.local_addr().map(|address| address.port()) else {
        return false;
    };
    let Ok(sender) = net::open_sender(LO, 0, 0) else {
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

/// Whether the test can run: multicast on loopback, and, if `second`, a
/// second loopback address (Linux). Said when not.
fn can_run(second: bool) -> bool {
    if second && !cfg!(target_os = "linux") {
        eprintln!("needs a second loopback address (Linux): skipped");
        return false;
    }
    if !loopback_multicast() {
        eprintln!("no multicast on loopback here: skipped");
        return false;
    }
    true
}

fn stream_on(name: &str, destination: Ipv4Addr, port: u16) -> StreamInfo {
    StreamInfo {
        name: name.to_string(),
        origin: LO,
        session_id: 1,
        session_version: 1,
        destination,
        port,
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

fn stream(name: &str, group: Ipv4Addr) -> StreamInfo {
    stream_on(name, group, PORT)
}

/// The audio of packet `i`: never zero (a frame never written reads as
/// zero), and exact in 24 bits.
fn samples(i: u32) -> Vec<f32> {
    (0..FRAMES as usize * CHANNELS)
        .map(|j| 0.25 + ((i as usize * 7 + j) % 512) as f32 / 4096.0)
        .collect()
}

/// Packets 0..`n` under `ssrc`, their timestamps `timestamp_offset` on.
fn packets(n: u32, ssrc: u32, timestamp_offset: u32) -> Vec<Vec<u8>> {
    let mut packetizer = Packetizer::new(PT, Encoding::L24, CHANNELS, ssrc, 1000);
    (0..n)
        .map(|i| {
            let mut out = Vec::new();
            packetizer.packet(
                (i * FRAMES).wrapping_add(timestamp_offset),
                &samples(i),
                &mut out,
            );
            out
        })
        .collect()
}

/// Which copies go out, and how the played stream is judged.
struct Script {
    n: u32,
    /// Leg B's copies go this many milliseconds after leg A's.
    b_behind_ms: u32,
    drop_a: HashSet<u32>,
    drop_b: HashSet<u32>,
    /// Leg B's packets carry this SSRC.
    b_ssrc: u32,
    /// Leg B's timestamps are this many frames from leg A's.
    b_timestamp_offset: u32,
    /// Leg B sends nothing before this packet.
    b_from: u32,
    /// On leg B, packet `i` goes after `i + 1` for each `i` here.
    swap_b: HashSet<u32>,
    /// On leg B, packet `i` goes twice, one copy right after the other,
    /// for each `i` here: a leg that repeats packets.
    dup_b: HashSet<u32>,
    /// Whether every packet played must be exactly what was sent, or
    /// silent where no copy came in time; else only what is played is
    /// checked, and the gaps returned.
    exact: bool,
    /// Each millisecond, leg B's copy goes before leg A's. Where leg B
    /// brings the stream, this thread catching up after a stall then does
    /// not send leg A's packet while leg B's last is more than the
    /// merger's 10 ms down time old (which, with leg A on another SSRC,
    /// is followed: the design's rule).
    b_first: bool,
}

impl Script {
    fn new(n: u32, b_behind_ms: u32) -> Script {
        Script {
            n,
            b_behind_ms,
            drop_a: HashSet::new(),
            drop_b: HashSet::new(),
            b_ssrc: SSRC,
            b_timestamp_offset: 0,
            b_from: 0,
            swap_b: HashSet::new(),
            dup_b: HashSet::new(),
            exact: true,
            b_first: false,
        }
    }

    fn b_sends(&self, i: u32) -> bool {
        i >= self.b_from && !self.drop_b.contains(&i)
    }

    /// Whether a copy of packet `i` the receiver can play reaches it by
    /// the time the player reads it.
    fn in_time(&self, i: u32) -> bool {
        let b_at = self.b_behind_ms + u32::from(self.swap_b.contains(&i));
        let b_plays = self.b_ssrc == SSRC && self.b_timestamp_offset == 0;
        !self.drop_a.contains(&i) || (b_plays && b_at < PLAY_BEHIND_MS && self.b_sends(i))
    }
}

/// Two legs, A and B, each sent from its own socket to its own address.
struct Pair {
    session: ReceiveSession,
    /// Each leg's socket and where it sends.
    sends: [(UdpSocket, SocketAddrV4); 2],
    reader: RingReader,
    /// Packets due in time that were not there when played.
    stalled: Vec<u32>,
    cursor: u64,
    events: Vec<ReceiveEvent>,
}

impl Pair {
    /// Receives `legs`; `None` (said) where this machine cannot. Leg A is
    /// sent from `from[0]` to its stream's address, leg B from `from[1]`.
    fn start(legs: [Leg; 2], from: [Ipv4Addr; 2]) -> Option<Pair> {
        let session = match ReceiveSession::start_redundant(
            &legs,
            ReceiveClock::Ptp(None),
            ReceiveOptions::default(),
            RedundancyOptions::new(ReceiverClass::A),
            StreamDescription::of(&legs[0].stream),
        ) {
            Ok(session) => session,
            Err(error) => {
                eprintln!("cannot receive on loopback here ({error}): skipped");
                return None;
            }
        };
        let send = |leg: &Leg, from: Ipv4Addr| {
            let to = SocketAddrV4::new(leg.stream.destination, leg.stream.port);
            net::open_sender(from, 0, 0).ok().map(|socket| (socket, to))
        };
        let reader = session.reader();
        Some(Pair {
            sends: [send(&legs[0], from[0])?, send(&legs[1], from[1])?],
            session,
            reader,
            stalled: Vec::new(),
            cursor: 0,
            events: Vec::new(),
        })
    }

    /// Two groups on `interfaces`, sent from 127.0.0.1.
    fn groups(groups: [Ipv4Addr; 2], interfaces: [Ipv4Addr; 2]) -> Option<Pair> {
        Pair::start(
            [
                Leg::new(interfaces[0], &stream("pair", groups[0])),
                Leg::new(interfaces[1], &stream("pair", groups[1])),
            ],
            [LO, LO],
        )
    }

    /// Sends `script`, paced at a packet a millisecond, and plays it: the
    /// gaps played (packets read as silence).
    fn send(&mut self, script: &Script) -> Vec<u32> {
        let a = packets(script.n, SSRC, 0);
        let b = if (script.b_ssrc, script.b_timestamp_offset) == (SSRC, 0) {
            a.clone()
        } else {
            packets(script.n, script.b_ssrc, script.b_timestamp_offset)
        };
        let start = Instant::now();
        let mut played = 0;
        let mut gaps = Vec::new();
        // When each packet's copy on each leg went: the player reads a
        // packet the allowance after its copy due in time went, so that
        // this thread running late sending is not taken for the session
        // running late.
        let mut sent: Vec<[Option<Instant>; 2]> = vec![[None; 2]; script.n as usize];
        let end = script.n + script.b_behind_ms.max(PLAY_BEHIND_MS) + 2;
        for tick in 0..end {
            let due = start + Duration::from_millis(tick as u64);
            while Instant::now() < due {
                std::thread::sleep(Duration::from_micros(200));
            }
            late_by(due.elapsed());
            let send_a = |sent: &mut Vec<[Option<Instant>; 2]>| {
                if tick < script.n && !script.drop_a.contains(&tick) {
                    let (socket, to) = &self.sends[0];
                    let _ = socket.send_to(&a[tick as usize], to);
                    sent[tick as usize][0] = Some(Instant::now());
                }
            };
            if !script.b_first {
                send_a(&mut sent);
            }
            if let Some(slot) = tick.checked_sub(script.b_behind_ms) {
                // Packet `slot` goes here, or its neighbour where they
                // are swapped.
                let i = if script.swap_b.contains(&slot) {
                    slot + 1
                } else if slot > 0 && script.swap_b.contains(&(slot - 1)) {
                    slot - 1
                } else {
                    slot
                };
                if i < script.n && script.b_sends(i) {
                    let (socket, to) = &self.sends[1];
                    let _ = socket.send_to(&b[i as usize], to);
                    if script.dup_b.contains(&i) {
                        let _ = socket.send_to(&b[i as usize], to);
                    }
                    sent[i as usize][1] = Some(Instant::now());
                }
            }
            if script.b_first {
                send_a(&mut sent);
            }
            while played < script.n && played + PLAY_BEHIND_MS <= tick {
                // Its copy due in time went at most the allowance (less
                // the leg's own delay) before this.
                let allowance = Duration::from_millis(PLAY_BEHIND_MS as u64);
                let i = played as usize;
                let b_delay = Duration::from_millis(script.b_behind_ms as u64);
                let went = match sent[i] {
                    [Some(a), _] => Some(a + allowance),
                    [None, Some(b)] if script.in_time(played) => {
                        Some(b + allowance.saturating_sub(b_delay))
                    }
                    _ => None,
                };
                if let Some(at) = went {
                    while Instant::now() < at {
                        std::thread::sleep(Duration::from_micros(200));
                    }
                }
                if !self.play(played, script) {
                    gaps.push(played);
                }
                played += 1;
            }
        }
        // Whatever comes after its play is late, and counted.
        std::thread::sleep(Duration::from_millis(100));
        // A copy sent in time and not there when played: on a machine
        // where the receiving thread has no real-time priority, a moment
        // it was not run (seen here once in several runs, one packet). It
        // must have come late, not been lost, and be rare.
        let counts = self.session.counts();
        if !self.stalled.is_empty() {
            println!(
                "measured: {} packet(s) due but not yet stored when played: {:?}",
                self.stalled.len(),
                self.stalled
            );
        }
        assert!(self.stalled.len() <= 5, "{:?}", self.stalled);
        assert!(
            counts.late >= self.stalled.len() as u64,
            "due packets missing, not late: {:?} {counts:?}",
            self.stalled
        );
        gaps
    }

    /// For a run in which no copy should come late: every packet late is
    /// one due and missing when played (`stalled`), and each of those
    /// came late, so none was lost.
    fn late_only_where_stalled(&self) {
        let counts = self.session.counts();
        assert_eq!(
            counts.late,
            self.stalled.len() as u64,
            "late other than the stalled {:?}: {counts:?}",
            self.stalled
        );
    }

    /// Plays packet `i`: marks it played and reads it. Whether it was
    /// there.
    fn play(&mut self, i: u32, script: &Script) -> bool {
        let mut out = vec![0.0f32; FRAMES as usize * CHANNELS];
        self.reader.mark_played((i + 1) * FRAMES);
        self.reader.read(i * FRAMES, &mut out);
        let there = out.iter().any(|s| *s != 0.0);
        if !there && script.exact && script.in_time(i) {
            // Due and not there: judged after the run (see `send`).
            self.stalled.push(i);
            return true;
        }
        if there || script.exact {
            let want = if script.exact && !script.in_time(i) {
                vec![0.0f32; out.len()]
            } else {
                samples(i)
            };
            assert_eq!(out, want, "packet {i} as played, {PLAY_BEHIND_MS} ms on");
        }
        there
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

    fn restarts(&mut self) -> Vec<RestartKind> {
        self.take_events()
            .iter()
            .filter_map(|e| match e {
                ReceiveEvent::SenderRestarted { kind } => Some(*kind),
                _ => None,
            })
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

    fn legs(&self) -> [anyway_stream::receive_session::LegCounts; 2] {
        [
            self.session.leg_counts(0).unwrap(),
            self.session.leg_counts(1).unwrap(),
        ]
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
    judged(|| {
        if !can_run(false) {
            return;
        }
        let Some(mut pair) = Pair::groups([group(1), group(2)], [LO, LO]) else {
            return;
        };
        let script = Script::new(1000, 2);
        pair.send(&script);
        let counts = pair.session.counts();
        let [a, b] = pair.legs();
        assert_eq!(counts.packets, 1000, "{counts:?}");
        assert_eq!(
            (
                counts.lost,
                counts.duplicates,
                counts.late - pair.stalled.len() as u64,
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
    });
}

/// Design test 1.
/// The second channel alone is kept, then the first is added while the
/// stream runs, in a gap of both legs, with only the second leg coming:
/// what is kept is played as sent from the other leg's copies, and the
/// channel added begins with the packet after the gap.
#[test]
fn a_channel_added_in_a_gap_with_the_second_leg_only_begins_after_it() {
    judged(|| {
        if !can_run(false) {
            return;
        }
        let legs = [
            Leg::new(LO, &stream("pair", group(41))),
            Leg::new(LO, &stream("pair", group(42))),
        ];
        let mut options = ReceiveOptions::default();
        options.used = ChannelSet::of([1]);
        let session = ReceiveSession::start_redundant(
            &legs,
            ReceiveClock::Ptp(None),
            options,
            RedundancyOptions::new(ReceiverClass::A),
            StreamDescription::of(&legs[0].stream),
        );
        let Ok(session) = session else {
            eprintln!("cannot receive on loopback here: skipped");
            return;
        };
        let socket = net::open_sender(LO, 0, 0).expect("a sender on loopback");
        let to = SocketAddrV4::new(legs[1].stream.destination, legs[1].stream.port);
        let packets = packets(140, SSRC, 0);
        let mut reader = session.reader();
        let send = |range: std::ops::Range<u32>, reader: &mut RingReader| {
            let last = range.end;
            for i in range {
                let _ = socket.send_to(&packets[i as usize], to);
                std::thread::sleep(Duration::from_millis(1));
            }
            let until = Instant::now() + Duration::from_secs(5);
            while reader.head() != Some(last * FRAMES) {
                assert!(Instant::now() < until, "packet {last} never came");
                std::thread::sleep(Duration::from_millis(1));
            }
        };
        send(0..40, &mut reader);
        // Packets 40 to 49 are never sent; the channel is added among them.
        session.use_channels(ChannelSet::of([0, 1])).unwrap();
        assert_eq!(session.used_channels(), ChannelSet::of([0, 1]));
        send(50..140, &mut reader);
        for i in 0..140 {
            let mut got = vec![9.0f32; FRAMES as usize * CHANNELS];
            reader.read(i * FRAMES, &mut got);
            let mut want = samples(i);
            for frame in want.chunks_mut(CHANNELS) {
                if (40..50).contains(&i) {
                    frame.fill(0.0);
                } else if i < 40 {
                    frame[0] = 0.0;
                }
            }
            assert_eq!(got, want, "packet {i}");
        }
        // The packets that never came are lost, once, and nothing else is.
        assert_eq!(session.counts().lost, 10);
        let mut lost = vec![false; 140 * FRAMES as usize];
        reader.lost_frames(0, &mut lost);
        let lost = lost.iter().filter(|lost| **lost).count();
        assert_eq!(lost, 10 * FRAMES as usize);
    });
}

#[test]
fn a_loss_on_either_leg_is_filled_from_the_other() {
    judged(|| {
        if !can_run(false) {
            return;
        }
        let Some(mut pair) = Pair::groups([group(3), group(4)], [LO, LO]) else {
            return;
        };
        // 2 % on each leg, never the same packet; leg B 9 ms behind, inside
        // Class A's 10 ms.
        let n = 2000;
        let mut script = Script::new(n, 9);
        script.drop_a = every(n, 50, 7);
        script.drop_b = every(n, 50, 31);
        let (lost_a, lost_b) = (script.drop_a.len() as u64, script.drop_b.len() as u64);
        assert_eq!(pair.send(&script), [], "no gap played");
        let counts = pair.session.counts();
        assert_eq!(counts.packets, n as u64, "{counts:?}");
        assert_eq!(
            (counts.lost, counts.late - pair.stalled.len() as u64),
            (0, 0),
            "{counts:?}"
        );
        let [a, b] = pair.legs();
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
    });
}

/// Design test 2: what both legs lost, and only that, is lost.
#[test]
fn a_loss_on_both_legs_is_lost_and_only_it() {
    judged(|| {
        if !can_run(false) {
            return;
        }
        let Some(mut pair) = Pair::groups([group(15), group(16)], [LO, LO]) else {
            return;
        };
        let n = 2000;
        let both = every(n, 100, 77);
        let mut script = Script::new(n, 5);
        script.drop_a = every(n, 50, 7).union(&both).copied().collect();
        script.drop_b = every(n, 50, 31).union(&both).copied().collect();
        let gaps = pair.send(&script);
        let mut want: Vec<u32> = both.iter().copied().collect();
        want.sort();
        assert_eq!(gaps, want, "silent where both legs lost, nowhere else");
        let counts = pair.session.counts();
        assert_eq!(
            (counts.lost, counts.late - pair.stalled.len() as u64),
            (both.len() as u64, 0),
            "{counts:?}"
        );
    });
}

/// Design test 3.
#[test]
fn a_leg_cut_for_two_seconds_and_back_leaves_no_gap() {
    judged(|| {
        if !can_run(false) {
            return;
        }
        let Some(mut pair) = Pair::groups([group(5), group(6)], [LO, LO]) else {
            return;
        };
        let n = 3500;
        let mut script = Script::new(n, 9);
        script.drop_a = (500..2500).collect();
        assert_eq!(pair.send(&script), [], "no gap played");
        let counts = pair.session.counts();
        assert_eq!(counts.packets, n as u64, "{counts:?}");
        assert_eq!(
            (
                counts.lost,
                counts.late - pair.stalled.len() as u64,
                counts.restarts(),
                counts.away
            ),
            (0, 0, 0, 0),
            "{counts:?}"
        );
        let [a, _] = pair.legs();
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
        assert_eq!(pair.restarts(), []);
        // Never held.
        assert!(pair.session.anchor().read().playing && !pair.session.anchor().away());
    });
}

/// Timed from its packets, the paths 9 ms apart, the first lost for six
/// seconds and back: the recovered clock keeps the sender's rate, where it
/// took the difference between the paths for one of up to 500 ppm.
#[test]
fn a_leg_cut_does_not_bend_the_clock_recovered_from_the_packets() {
    judged(|| {
        if !can_run(false) {
            return;
        }
        let Some(mut pair) = Pair::groups([group(43), group(44)], [LO, LO]) else {
            return;
        };
        let clock = pair.session.clock();
        let running_late = pair.session.running_late();
        let done = Arc::new(AtomicBool::new(false));
        let watcher = std::thread::spawn({
            let done = done.clone();
            move || {
                let (mut most, mut allowed) = (0.0f64, 0);
                while !done.load(Ordering::Relaxed) {
                    let drift = clock.clock().map_or(0.0, |model| model.drift);
                    most = most.max(drift.abs() * 1e6);
                    allowed = allowed.max(running_late.load(Ordering::Relaxed));
                    std::thread::sleep(Duration::from_millis(50));
                }
                (most, allowed)
            }
        });
        let mut script = Script::new(16_000, 9);
        script.drop_a = (8_000..14_000).collect();
        let gaps = pair.send(&script);
        done.store(true, Ordering::Relaxed);
        let (ppm, allowed) = watcher.join().unwrap();
        println!("measured: at most {ppm:.0} ppm off, {allowed} frames allowed");
        assert_eq!(gaps, []);
        assert!(ppm < 100.0, "{ppm} ppm");
        assert!(allowed >= 9 * 48 - 24, "{allowed} frames for 9 ms");
    });
}

/// Timed from its packets, both paths alike: the first takes 15 ms longer
/// from 12 s on, the second brings every packet as before. The recovered
/// clock stays where it was.
#[test]
fn a_leg_that_slows_down_does_not_move_the_clock_while_the_other_is_on_time() {
    judged(|| {
        if !can_run(false) {
            return;
        }
        const LONGER: u32 = 15;
        const FROM: u32 = 12_000;
        const N: u32 = 24_000;
        let groups = [group(45), group(46)];
        let Some(pair) = Pair::groups(groups, [LO, LO]) else {
            return;
        };
        let clock = pair.session.clock();
        let sender = std::thread::spawn(move || {
            let socket = net::open_sender(LO, 0, 0).unwrap();
            let all = packets(N, SSRC, 0);
            let start = Instant::now();
            for tick in 0..N {
                let due = start + Duration::from_millis(tick as u64);
                while Instant::now() < due {
                    std::thread::sleep(Duration::from_micros(200));
                }
                late_by(due.elapsed());
                if !(FROM..FROM + LONGER).contains(&tick) {
                    let longer = if tick >= FROM { LONGER } else { 0 };
                    let _ = socket.send_to(&all[(tick - longer) as usize], (groups[0], PORT));
                }
                let _ = socket.send_to(&all[tick as usize], (groups[1], PORT));
            }
        });
        let from = Instant::now();
        let (mut ppm, mut stood, mut moved_us) = (0.0f64, None, 0);
        while !sender.is_finished() {
            if let Some(model) = clock.clock().filter(|_| from.elapsed().as_secs() >= 10) {
                ppm = ppm.max(model.drift.abs() * 1e6);
                let now = local_now_ns();
                let line = model.ptp_ns(now) - now;
                moved_us = moved_us.max((line - *stood.get_or_insert(line)).abs() / 1_000);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        sender.join().unwrap();
        println!("measured: at most {ppm:.0} ppm off, the line moved {moved_us} us");
        assert!(ppm < 100.0, "{ppm} ppm");
        assert!(moved_us < 1_500, "{moved_us} us");
    });
}

/// Design test 4, first half.
#[test]
fn a_leg_later_than_its_class_is_said_and_does_not_protect() {
    judged(|| {
        if !can_run(false) {
            return;
        }
        let Some(mut pair) = Pair::groups([group(7), group(8)], [LO, LO]) else {
            return;
        };
        // 15 ms: beyond Class A's 10 ms, within the player's 20.
        let mut script = Script::new(1000, 15);
        script.drop_a = every(1000, 100, 50);
        assert_eq!(pair.send(&script), []);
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
        let counts = pair.session.counts();
        assert_eq!(
            (counts.lost, counts.late - pair.stalled.len() as u64),
            (0, 0),
            "{counts:?}"
        );
        assert!(pair.session.leg_counts(1).unwrap().beyond_bound > 0);
    });
}

/// Design test 4, second half: with leg A cut, leg B's copies come later
/// than the player reads; the silence is counted late, the offset a
/// player keeps is not raised, and the events say why.
#[test]
fn a_cut_with_the_other_leg_too_late_is_late_and_raises_no_offset() {
    judged(|| {
        if !can_run(false) {
            return;
        }
        let Some(mut pair) = Pair::groups([group(17), group(18)], [LO, LO]) else {
            return;
        };
        // 30 ms: beyond Class A, and beyond the 20 ms the player allows.
        let n = 3000;
        let mut script = Script::new(n, 30);
        script.drop_a = (1000..2000).collect();
        let gaps = pair.send(&script);
        assert_eq!(gaps, (1000..2000).collect::<Vec<_>>());
        let counts = pair.session.counts();
        assert_eq!(
            (
                counts.lost,
                counts.late - pair.stalled.len() as u64,
                counts.late_frames,
                counts.restarts()
            ),
            (0, 1000, 1000 * FRAMES as u64, 0),
            "{counts:?}"
        );
        // A player's redundant offset, settled: the late audio raises nothing.
        let allowance = RedundancyOptions::new(ReceiverClass::A).network_allowance_ms();
        let mut offset = LinkOffset::redundant(RATE, (allowance * 48.0) as u32, RATE);
        for _ in 0..25 {
            offset.before_block(480, 480);
        }
        assert!(!offset.cover_network(counts.late_frames as u32));
        assert_eq!(offset.raises(), 0);
        let events = pair.leg_events();
        assert!(
            matches!(
                events.as_slice(),
                [
                    ReceiveEvent::LegTooLate { leg: 1, .. },
                    ReceiveEvent::ProtectionLost {
                        leg: 1,
                        reason: ProtectionLoss::TooLate
                    },
                    ReceiveEvent::LegSilent { leg: 0 },
                    ReceiveEvent::LegBack { leg: 0, .. },
                ]
            ),
            "{events:?}"
        );
    });
}

/// Design test 5.
#[test]
fn packets_swapped_on_one_leg_are_counted_reordered_and_play_in_order() {
    judged(|| {
        if !can_run(false) {
            return;
        }
        let Some(mut pair) = Pair::groups([group(19), group(20)], [LO, LO]) else {
            return;
        };
        let n = 2000;
        let mut script = Script::new(n, 2);
        script.swap_b = every(n, 100, 40);
        // Leg A lost both of each pair: leg B's, swapped, are the stream's.
        script.drop_a = script.swap_b.iter().flat_map(|&i| [i, i + 1]).collect();
        assert_eq!(pair.send(&script), []);
        let swaps = script.swap_b.len() as u64;
        let [a, b] = pair.legs();
        assert_eq!((b.reordered, b.lost), (swaps, 0), "{b:?}");
        assert_eq!((a.reordered, a.lost), (0, 2 * swaps), "{a:?}");
        let counts = pair.session.counts();
        assert_eq!(
            (counts.lost, counts.late - pair.stalled.len() as u64),
            (0, 0),
            "{counts:?}"
        );
        // At the receiver each swapped pair comes after the packet past it
        // (leg A's, in time): both are counted reordered there.
        assert_eq!(counts.reordered, 2 * swaps, "{counts:?}");
    });
}

/// The difference between the legs at Class A's bound (10 ms), the
/// earlier leg cut for a second: the later leg still fills every packet
/// in time for a player at Class A's allowance (20 ms), and nothing is
/// lost, held or restarted. Whether a leg exactly at the bound is said to
/// be too late depends on this machine's timing of the two sends, so it
/// is not judged here; that it still repairs is.
#[test]
fn a_leg_at_the_edge_of_class_a_fills_a_cut_of_the_other() {
    judged(|| {
        if !can_run(false) {
            return;
        }
        let Some(mut pair) = Pair::groups([group(31), group(32)], [LO, LO]) else {
            return;
        };
        let n = 2500;
        let mut script = Script::new(n, 10);
        script.drop_a = (500..1500).collect();
        assert_eq!(pair.send(&script), [], "no gap played");
        let counts = pair.session.counts();
        assert_eq!(counts.packets, n as u64, "{counts:?}");
        assert_eq!(
            (
                counts.lost,
                counts.late - pair.stalled.len() as u64,
                counts.restarts(),
                counts.away
            ),
            (0, 0, 0, 0),
            "{counts:?}"
        );
        let [_, b] = pair.legs();
        println!(
            "measured: leg B {:.2} ms behind, {} copies beyond the bound",
            b.lag_ns / 1e6,
            b.beyond_bound
        );
        assert_eq!(b.outside_window, 0, "{b:?}");
        assert_eq!(pair.restarts(), []);
        assert!(pair.session.anchor().read().playing && !pair.session.anchor().away());
    });
}

/// A leg that sends some packets twice: the repeat is counted on that
/// leg as its own duplicate, never played twice, and the stream after
/// the merge has no duplicates and no loss.
#[test]
fn a_leg_that_repeats_packets_counts_them_on_itself_and_plays_each_once() {
    judged(|| {
        if !can_run(false) {
            return;
        }
        let Some(mut pair) = Pair::groups([group(33), group(34)], [LO, LO]) else {
            return;
        };
        let n = 2000;
        let mut script = Script::new(n, 3);
        script.dup_b = every(n, 20, 11);
        // Some of the repeated ones are leg B's alone, so it plays them.
        script.drop_a = every(n, 40, 11);
        assert_eq!(pair.send(&script), [], "no gap played");
        let counts = pair.session.counts();
        assert_eq!(counts.packets, n as u64, "{counts:?}");
        assert_eq!(
            (
                counts.lost,
                counts.duplicates,
                counts.late - pair.stalled.len() as u64
            ),
            (0, 0, 0),
            "{counts:?}"
        );
        let [a, b] = pair.legs();
        assert_eq!(b.duplicates, script.dup_b.len() as u64, "{b:?}");
        assert_eq!(a.duplicates, 0, "{a:?}");
        assert_eq!(a.first + b.first, n as u64, "each packet played once");
    });
}

/// Design test 6.
#[test]
fn a_leg_absent_from_the_start_is_said_once_and_its_coming_restores() {
    judged(|| {
        if !can_run(false) {
            return;
        }
        let Some(mut pair) = Pair::groups([group(21), group(22)], [LO, LO]) else {
            return;
        };
        let mut script = Script::new(4000, 2);
        script.b_from = 3000;
        assert_eq!(pair.send(&script), []);
        pair.late_only_where_stalled();
        assert_eq!(
            pair.leg_events(),
            [
                ReceiveEvent::ProtectionLost {
                    leg: 1,
                    reason: ProtectionLoss::NeverHeard
                },
                ReceiveEvent::ProtectionRestored,
            ]
        );
        let [a, b] = pair.legs();
        assert_eq!((a.packets, b.packets), (4000, 1000));
        assert_eq!(pair.session.counts().lost, 0);
    });
}

/// Design test 7, first half.
#[test]
fn a_leg_on_another_ssrc_is_said_to_disagree_and_not_played() {
    judged(|| {
        if !can_run(false) {
            return;
        }
        let Some(mut pair) = Pair::groups([group(9), group(10)], [LO, LO]) else {
            return;
        };
        let mut script = Script::new(1500, 1);
        script.b_ssrc = SSRC + 1;
        assert_eq!(pair.send(&script), []);
        pair.late_only_where_stalled();
        let counts = pair.session.counts();
        assert_eq!(
            (counts.packets, counts.other_senders, counts.restarts()),
            (1500, 0, 0),
            "{counts:?}"
        );
        let events = pair.leg_events();
        assert_eq!(
            events,
            [
                ReceiveEvent::LegsDisagree {
                    leg: 1,
                    playing: 0,
                    what: LegDisagreement::Ssrc
                },
                ReceiveEvent::ProtectionLost {
                    leg: 1,
                    reason: ProtectionLoss::Disagrees
                },
            ]
        );
        let [_, b] = pair.legs();
        assert_eq!(b.first, 0);
        assert!(b.ssrc_differs > 1000, "{b:?}");
    });
}

/// The PM's ruling: the first stream heard plays, whichever leg brings
/// it. A misconfigured leg heard first is played, and the leg that
/// disagrees with it is said once, naming both.
#[test]
fn a_misconfigured_leg_heard_first_is_played_and_the_other_is_said_once() {
    judged(|| {
        if !can_run(false) {
            return;
        }
        let Some(mut pair) = Pair::groups([group(36), group(37)], [LO, LO]) else {
            return;
        };
        let n = 2000;
        let mut script = Script::new(n, 1);
        // Leg B, on another SSRC, is heard 100 ms before leg A starts.
        script.b_ssrc = SSRC + 1;
        script.drop_a = (0..100).collect();
        script.exact = false;
        // Leg B, the leg played, sends first each millisecond (see
        // `Script::b_first`).
        script.b_first = true;
        let gaps = pair.send(&script);
        assert_eq!(gaps, [], "leg B's stream plays throughout");
        let events = pair.leg_events();
        assert_eq!(
            events,
            [
                ReceiveEvent::LegsDisagree {
                    leg: 0,
                    playing: 1,
                    what: LegDisagreement::Ssrc
                },
                ReceiveEvent::ProtectionLost {
                    leg: 0,
                    reason: ProtectionLoss::Disagrees
                },
            ]
        );
        assert_eq!(
            events[0].to_string(),
            "warning: leg A carries another SSRC than leg B, which is played: it is not \
         played while leg B brings the stream."
        );
        let [a, b] = pair.legs();
        assert_eq!((a.first, b.first), (0, n as u64), "{a:?} {b:?}");
        let counts = pair.session.counts();
        assert_eq!((counts.restarts(), counts.lost), (0, 0), "{counts:?}");
    });
}

/// The PM's rulings on the merger's follow rule: leg A, the stream
/// played, pauses for 10, 20 and 30 ms (its packets lost) while leg B,
/// misconfigured, keeps sending: on another SSRC, or on the stream's SSRC
/// with another timestamp base. Leg B never brought the stream, so its
/// run of packets starts over each time leg A brings the stream, and
/// never reaches the 50 packets and 50 ms a switch needs: the stream
/// stays leg A's, and only the paused packets are missing.
#[test]
fn a_pause_of_the_leg_played_does_not_move_the_stream_to_a_disagreeing_leg() {
    judged(|| {
        if !can_run(false) {
            return;
        }
        for (what, groups) in [("ssrc", [41, 42]), ("timestamp", [43, 44])] {
            let Some(mut pair) = Pair::groups([group(groups[0]), group(groups[1])], [LO, LO])
            else {
                return;
            };
            let n = 2000;
            let mut script = Script::new(n, 1);
            if what == "ssrc" {
                script.b_ssrc = SSRC + 1;
            } else {
                script.b_timestamp_offset = 12_345;
            }
            script.exact = false;
            let paused: Vec<u32> = (500..510).chain(1000..1020).chain(1500..1530).collect();
            script.drop_a = paused.iter().copied().collect();
            let gaps = pair.send(&script);
            // The merger's decisions, exact: every packet of leg A's handed
            // on, none of leg B's, no restart.
            let [a, b] = pair.legs();
            assert_eq!(
                (a.first, b.first),
                (n as u64 - 60, 0),
                "{what}: {a:?} {b:?}"
            );
            assert_eq!(b.held_back, n as u64, "{what}: {b:?}");
            let counts = pair.session.counts();
            assert_eq!(
                (counts.ssrc_changes, counts.other_senders, counts.restarts()),
                (0, 0, 0),
                "{what}: {counts:?}"
            );
            // What the player saw: the paused packets missing, and any other
            // gap only a packet this machine stored after its play (a loaded
            // machine's stall: seen once, 21 packets), counted late.
            assert!(paused.iter().all(|i| gaps.contains(i)), "{what}: {gaps:?}");
            let extra = gaps.iter().filter(|i| !paused.contains(i)).count() as u64;
            assert_eq!(counts.late, extra, "{what}: {gaps:?} {counts:?}");
        }
    });
}

/// Design test 7, second half, the degrade ruled in the design (Q3):
/// with the stream's own leg cut, the other leg's stream is taken, as a
/// sender restart, after a gap.
#[test]
fn with_its_leg_cut_a_leg_on_another_ssrc_is_taken_as_a_restart() {
    judged(|| {
        if !can_run(false) {
            return;
        }
        let Some(mut pair) = Pair::groups([group(23), group(24)], [LO, LO]) else {
            return;
        };
        let n = 3000;
        let mut script = Script::new(n, 1);
        script.b_ssrc = SSRC + 1;
        script.drop_a = (1500..n).collect();
        script.exact = false;
        let gaps = pair.send(&script);
        // Timed from its packets, the session tells a restart in its counts
        // (the event is a PTP-timed session's).
        let counts = pair.session.counts();
        assert_eq!(
            (counts.ssrc_changes, counts.restarts(), counts.lost),
            (1, 1, 0),
            "{counts:?}"
        );
        // A gap from the cut until leg B's stream was taken, played as
        // silence, and nothing missing after it.
        assert!(!gaps.is_empty(), "a gap at the restart");
        assert_eq!(gaps[0], 1500, "{gaps:?}");
        assert!(
            gaps.windows(2).all(|w| w[1] == w[0] + 1),
            "one gap: {gaps:?}"
        );
        assert!(gaps.len() < 1000, "taken within a second: {gaps:?}");
        println!(
            "measured: leg B's stream taken {} ms after leg A was cut",
            gaps.len()
        );
        let [_, b] = pair.legs();
        // The gap counted. Exact, as it is counting alone: every packet of
        // leg B was held back for its SSRC or handed on; the receiver takes
        // a new sender on the 50th packet in a row from it (its
        // `RESTART_AFTER`), so 50 are counted as another sender's and 49 of
        // them not stored; every other packet was stored.
        let counts = pair.session.counts();
        println!("measured: {b:?} {counts:?}");
        let held = b.ssrc_differs - 1500;
        assert_eq!(b.ssrc_differs + b.first, n as u64, "{b:?}");
        assert_eq!(counts.other_senders, 50, "{counts:?}");
        assert_eq!(counts.packets, n as u64 - held - 49, "{counts:?}");
        // Bounded, as it depends on the order the two legs' packets are
        // read in: the merger follows leg B at the 50th of its packets in a
        // row with leg A not bringing the stream (the run starts over each
        // time leg A does). Leg A's last packet, 1499, goes a tick before leg
        // B's copy of it, so the run is leg B's 1498 to 1547 and 47 are held
        // after the cut (seen: 47). The gap the player saw may also take in a
        // packet stored late (at most the 5 `send` allows).
        assert!((45..=55).contains(&held), "{b:?}");
        let gap = held + 49;
        assert!(
            (gap..=gap + 5).contains(&(gaps.len() as u64)),
            "gap {} for {gap} not stored: {b:?} {counts:?}",
            gaps.len()
        );
    });
}

/// Another sender on the second path, from an address of its own: not played when the stream's
/// own path is cut, and said; played when the program names it.
#[test]
fn a_stranger_on_the_second_path_is_played_only_when_named() {
    judged(|| {
        if !can_run(true) {
            return;
        }
        let legs = [
            Leg::new(LO, &stream("stranger", group(45))),
            Leg::new(LO, &stream("stranger", group(46))),
        ];
        let Some(mut pair) = Pair::start(legs, [LO, LO2]) else {
            return;
        };
        let n = 4000;
        let mut script = Script::new(n, 1);
        script.b_ssrc = SSRC + 1;
        script.drop_a = (1500..n).collect();
        script.exact = false;
        let gaps = pair.send(&script);
        assert!((1500..n).all(|i| gaps.contains(&i)), "{gaps:?}");
        assert_eq!(pair.session.counts().ssrc_changes, 0);
        let events = pair.take_events().to_vec();
        let count = |wanted: ReceiveEvent| events.iter().filter(|e| **e == wanted).count();
        let refused = ReceiveEvent::StrangerRefused {
            leg: 1,
            address: LO2,
            ssrc: SSRC + 1,
        };
        let only = ReceiveEvent::OnlyStrangers {
            leg: 1,
            address: LO2,
            several: false,
        };
        assert_eq!((count(refused), count(only)), (1, 1), "{events:?}");
        let [a, b] = [0, 1].map(|leg| pair.session.leg_senders(leg).unwrap());
        assert_eq!((a.playing, a.refused), (Some(LO), None));
        assert_eq!(b.playing, None);
        assert_eq!(pair.session.leg_state(1), Some(LegState::Disagrees));
        assert!(pair.session.leg_counts(1).unwrap().strangers > 3_800);
        assert_eq!(
            b.refused.map(|r| (r.address, r.ssrc)),
            Some((LO2, SSRC + 1))
        );

        assert!(!pair.session.follow_sender(2, LO2), "there is no such leg");
        assert!(pair.session.follow_sender(1, LO2));
        script.drop_a = (0..n).collect();
        pair.send(&script);
        let [_, b] = pair.legs();
        assert!(b.first > 3_500, "{b:?}");
        assert_eq!(pair.session.leg_senders(1).unwrap().playing, Some(LO2));
    });
}

/// Design test 7b timed by "PTP" (this machine's clock), as design
/// section 6 asks: one `SenderRestarted{NewSsrc}` when leg A, the stream
/// played, is cut and leg B's other SSRC is taken, and the gap counted
/// in leg B's packets held back.
#[test]
fn timed_by_ptp_a_leg_on_another_ssrc_taken_after_a_cut_is_one_restart() {
    judged(|| {
        if !can_run(false) {
            return;
        }
        let (a, b) = (
            timed_stream(group(38), 0, 7072),
            timed_stream(group(39), 0, 7072),
        );
        let session = start_timed(&a, &b);
        let stamping = Arc::new(Mutex::new(Stamping {
            offset: 0,
            ssrc: 0x5eed_0007,
            sequence_base: 1,
            quiet_until: 0,
            b_ssrc: Some(0x5eed_0008),
            a_cut: false,
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let to = [
            SocketAddrV4::new(a.destination, PORT),
            SocketAddrV4::new(b.destination, PORT),
        ];
        // Leg A heard first, so its stream is the one played.
        let sender = send_timed([LO, LO], to, [0, 2], stamping.clone(), stop.clone());
        let wait = |done: &mut dyn FnMut() -> bool| {
            let until = Instant::now() + Duration::from_secs(10);
            while Instant::now() < until && !done() {
                std::thread::sleep(Duration::from_millis(20));
            }
            done()
        };
        assert!(wait(&mut || session.counts().packets > 500));
        assert!(session.anchor().read().playing);
        let (mut cursor, mut seen) = (0, Vec::new());
        stamping.lock().unwrap().a_cut = true;
        let held_at_cut = session.leg_counts(1).unwrap().ssrc_differs;
        let restarted = wait(&mut || {
            seen.extend(session.events(&mut cursor));
            seen.iter()
                .any(|e| matches!(e, ReceiveEvent::SenderRestarted { .. }))
        });
        std::thread::sleep(Duration::from_millis(500));
        seen.extend(session.events(&mut cursor));
        stop.store(true, Ordering::Relaxed);
        sender.join().unwrap();
        assert!(restarted, "{seen:?}");
        let restarts: Vec<_> = seen
            .iter()
            .filter(|e| matches!(e, ReceiveEvent::SenderRestarted { .. }))
            .collect();
        assert_eq!(
            restarts,
            [&ReceiveEvent::SenderRestarted {
                kind: RestartKind::NewSsrc
            }],
            "{seen:?}"
        );
        assert!(session.anchor().read().playing);
        // The gap: leg B's packets held back after the cut, until its stream
        // was taken (1 ms packets), and none since.
        let b_counts = session.leg_counts(1).unwrap();
        let gap = b_counts.ssrc_differs - held_at_cut;
        println!("measured: {gap} of leg B's packets held back after leg A was cut");
        // About the 50 packets in a row a switch needs (the count at the cut
        // is read while packets come, so a few either way).
        assert!((30..=70).contains(&gap), "{b_counts:?}");
        assert!(b_counts.first > 400, "{b_counts:?}");
        assert_eq!(session.counts().ssrc_changes, 1);
    });
}

/// Design test 8.
#[test]
fn a_leg_with_its_timestamps_offset_is_said_to_disagree_and_not_played() {
    judged(|| {
        if !can_run(false) {
            return;
        }
        let Some(mut pair) = Pair::groups([group(25), group(26)], [LO, LO]) else {
            return;
        };
        let mut script = Script::new(1500, 1);
        script.b_timestamp_offset = 12_345;
        assert_eq!(pair.send(&script), []);
        pair.late_only_where_stalled();
        let events = pair.leg_events();
        assert_eq!(
            events,
            [
                ReceiveEvent::LegsDisagree {
                    leg: 1,
                    playing: 0,
                    what: LegDisagreement::Timestamps
                },
                ReceiveEvent::ProtectionLost {
                    leg: 1,
                    reason: ProtectionLoss::Disagrees
                },
            ]
        );
        let counts = pair.session.counts();
        assert_eq!((counts.restarts(), counts.lost), (0, 0), "{counts:?}");
        let [_, b] = pair.legs();
        assert_eq!(b.first, 0);
        assert!(b.timestamp_differs > 1000, "{b:?}");
    });
}

/// RFC 7104 section 4.1: one stream sent twice to one group from two
/// sources, each media section naming its own; started from the
/// description through `Leg::from_sdp`, each leg takes only its own
/// source's copies.
#[test]
fn one_group_from_two_sources_is_two_legs_from_the_description() {
    judged(|| {
        if !can_run(true) {
            return;
        }
        let g = group(40);
        let section = |mid: &str, source: Ipv4Addr| {
            format!(
                "m=audio {PORT} RTP/AVP 97\r\nc=IN IP4 {g}/0\r\n\
             a=source-filter: incl IN IP4 {g} {source}\r\n\
             a=rtpmap:97 L24/48000/2\r\na=ptime:1\r\na=mediaclk:direct=0\r\n\
             a=ts-refclk:local\r\na=mid:{mid}\r\n"
            )
        };
        let text = format!(
            "v=0\r\no=- 7104 1 IN IP4 {LO}\r\ns=Two sources\r\nt=0 0\r\na=group:DUP A B\r\n{}{}",
            section("A", LO),
            section("B", LO2)
        );
        let sdp = Sdp::parse(&text).unwrap();
        let dup = sdp.duplicates().remove(0).expect("a DUP group");
        let legs: Vec<Leg> = dup
            .streams()
            .iter()
            .map(|stream| Leg::from_sdp(LO, &sdp, stream))
            .collect();
        assert_eq!(
            (legs[0].sources.as_slice(), legs[1].sources.as_slice()),
            (&[LO][..], &[LO2][..])
        );
        let Some(mut pair) = Pair::start([legs[0].clone(), legs[1].clone()], [LO, LO2]) else {
            panic!("refused: two sources tell the legs apart");
        };
        let n = 1500;
        let mut script = Script::new(n, 3);
        script.drop_a = every(n, 50, 7);
        script.drop_b = every(n, 50, 31);
        assert_eq!(pair.send(&script), []);
        pair.late_only_where_stalled();
        let [a, b] = pair.legs();
        // Each leg's socket had its own source's copies, and only those.
        assert_eq!(
            (a.packets, b.packets),
            (
                (n as usize - script.drop_a.len()) as u64,
                (n as usize - script.drop_b.len()) as u64
            ),
            "{a:?} {b:?}"
        );
        assert_eq!((a.lost, b.lost), (30, 30));
        assert_eq!(
            (
                pair.session.leg_foreign_packets(0),
                pair.session.leg_foreign_packets(1)
            ),
            (0, 0)
        );
        let counts = pair.session.counts();
        assert_eq!((counts.packets, counts.lost), (n as u64, 0), "{counts:?}");
    });
}

/// Two unicast legs to two of this machine's addresses on one port: each
/// leg's socket gets its own leg's copies only.
#[test]
fn unicast_legs_on_one_port_each_get_their_own_copies() {
    judged(|| {
        if !can_run(true) {
            return;
        }
        let port = 5014;
        let legs = [
            Leg::new(LO, &stream_on("unicast", LO, port)),
            Leg::new(LO2, &stream_on("unicast", LO2, port)),
        ];
        let Some(mut pair) = Pair::start(legs, [LO, LO]) else {
            panic!("two unicast legs on one port are received");
        };
        let n = 1500;
        let mut script = Script::new(n, 3);
        script.drop_a = every(n, 50, 7);
        script.drop_b = every(n, 50, 31);
        assert_eq!(pair.send(&script), []);
        pair.late_only_where_stalled();
        let [a, b] = pair.legs();
        assert_eq!(
            (a.packets, b.packets, a.lost, b.lost),
            (1470, 1470, 30, 30),
            "{a:?} {b:?}"
        );
        assert_eq!(a.first + b.first, n as u64);
        let counts = pair.session.counts();
        assert_eq!((counts.packets, counts.lost), (n as u64, 0), "{counts:?}");
        assert_eq!(pair.session.foreign_packets(), 0);
    });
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
    let socket = net::open_sender(LO, 0, 0).unwrap();
    std::thread::spawn(move || {
        let all = packets(n, SSRC, 0);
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

/// Design test 9.
#[test]
fn one_legs_interface_gone_holds_nothing_and_both_gone_hold() {
    judged(|| {
        if !can_run(true) {
            return;
        }
        let groups = [group(11), group(12)];
        let Some(mut pair) = Pair::groups(groups, [LO, LO2]) else {
            return;
        };
        // Leg B's interface goes at 0.5 s and B's copies stop with it; they
        // come back once its interface is back. Each change takes up to
        // 2.25 s to be seen (see `anyway_stream::link`).
        let on = [
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicBool::new(true)),
        ];
        let stop = Arc::new(AtomicBool::new(false));
        let sender = send_in_background(groups, 20_000, 9, on.clone(), stop.clone());
        std::thread::sleep(Duration::from_millis(500));
        link::set_away_for_test(LO2, true);
        on[1].store(false, Ordering::Relaxed);
        let gone = pair.wait_for(5, |e| *e == ReceiveEvent::LegInterfaceGone { leg: 1 });
        std::thread::sleep(Duration::from_millis(200));
        let held = pair.session.anchor().away();
        link::set_away_for_test(LO2, false);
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
        let groups = [group(13), group(14)];
        let Some(mut pair) = Pair::groups(groups, [LO, LO]) else {
            return;
        };
        let on = [
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicBool::new(true)),
        ];
        let stop = Arc::new(AtomicBool::new(false));
        let sender = send_in_background(groups, 20_000, 0, on.clone(), stop.clone());
        std::thread::sleep(Duration::from_millis(500));
        link::set_away_for_test(LO, true);
        for leg in &on {
            leg.store(false, Ordering::Relaxed);
        }
        let gone = pair.wait_for(5, |e| *e == ReceiveEvent::InterfaceGone);
        let held = pair.session.anchor().away();
        link::set_away_for_test(LO, false);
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
    });
}

/// "PTP" for the PTP-timed test: this machine's own clock, which the
/// sender stamps by too.
fn local_clock() -> Arc<SharedStreamClock> {
    let clock = Arc::new(SharedStreamClock::new());
    clock.publish(Some(ClockModel::fixed(0, 0)));
    clock
}

/// What the PTP-timed sender stamps its packets with, changed at a
/// restart.
#[derive(Clone, Copy)]
struct Stamping {
    offset: u32,
    ssrc: u32,
    sequence_base: u16,
    quiet_until: i64,
    /// Leg B's SSRC, where it is not `ssrc`.
    b_ssrc: Option<u32>,
    /// Leg A sends nothing.
    a_cut: bool,
}

/// Sends L24 stereo 1 ms packets in real time, each stamped with the
/// offset plus the frame "PTP" time had at its first sample, made when
/// its last sample is due: leg A's copy `delay_ms[0]` after that, from
/// `from[0]` to `to[0]`, and leg B's `delay_ms[1]` after, from `from[1]`
/// to `to[1]`.
fn send_timed(
    from: [Ipv4Addr; 2],
    to: [SocketAddrV4; 2],
    delay_ms: [i64; 2],
    stamping: Arc<Mutex<Stamping>>,
    stop: Arc<AtomicBool>,
) -> std::thread::JoinHandle<()> {
    let sockets = [
        net::open_sender(from[0], 0, 0).unwrap(),
        net::open_sender(from[1], 0, 0).unwrap(),
    ];
    std::thread::spawn(move || {
        let media = MediaClock {
            sample_rate: RATE,
            offset: 0,
        };
        let first = media.frame(local_now_ns()) / FRAMES as i64 * FRAMES as i64;
        // Copies made, waiting for their leg's delay: when, which leg.
        let mut waiting: std::collections::VecDeque<(i64, usize, Vec<u8>)> = Default::default();
        let mut frame = first;
        let mut packet = vec![0u8; 12 + FRAMES as usize * CHANNELS * 3];
        while !stop.load(Ordering::Relaxed) {
            let due = media.ptp_ns(frame + FRAMES as i64);
            let next = waiting.iter().map(|w| w.0).min().unwrap_or(i64::MAX);
            net::sleep_until(due.min(next));
            let now = local_now_ns();
            while let Some(k) = waiting.iter().position(|w| w.0 <= now) {
                let (_, leg, copy) = waiting.remove(k).unwrap();
                let _ = sockets[leg].send_to(&copy, to[leg]);
            }
            if now < due {
                continue;
            }
            let stamp = *stamping.lock().unwrap();
            if now >= stamp.quiet_until {
                let index = ((frame - first) / FRAMES as i64) as u16;
                let timestamp = (frame as u32).wrapping_add(stamp.offset);
                RtpHeader {
                    marker: false,
                    payload_type: PT,
                    sequence: stamp.sequence_base.wrapping_add(index),
                    timestamp,
                    ssrc: stamp.ssrc,
                }
                .write(&mut packet);
                for (k, byte) in packet[12..].iter_mut().enumerate() {
                    *byte = (timestamp as usize + k) as u8 | 1;
                }
                for (leg, delay) in delay_ms.iter().enumerate() {
                    if leg == 0 && stamp.a_cut {
                        continue;
                    }
                    if leg == 1 {
                        if let Some(ssrc) = stamp.b_ssrc {
                            packet[8..12].copy_from_slice(&ssrc.to_be_bytes());
                        }
                    }
                    if *delay == 0 {
                        let _ = sockets[leg].send_to(&packet, to[leg]);
                    } else {
                        waiting.push_back((now + delay * MS, leg, packet.clone()));
                    }
                }
            }
            frame += FRAMES as i64;
        }
    })
}

/// A stream timed by "PTP" (this machine's clock) on two groups on
/// loopback, its description read again from SAP announcements of
/// `origin`.
fn timed_stream(destination: Ipv4Addr, offset: u32, session_id: u64) -> StreamInfo {
    StreamInfo {
        session_id,
        ref_clock: RefClock::Ptp {
            grandmaster: ClockIdentity([0x00, 0x11, 0x22, 0xff, 0xfe, 0x33, 0x44, 0x55]),
            domain: 0,
        },
        media_clock_offset: Some(offset),
        ..stream("timed", destination)
    }
}

fn start_timed(a: &StreamInfo, b: &StreamInfo) -> ReceiveSession {
    let offset = a.media_clock_offset.unwrap_or(0);
    ReceiveSession::start_redundant(
        &[Leg::new(LO, a), Leg::new(LO, b)],
        ReceiveClock::Host(local_clock()),
        ReceiveOptions::default(),
        RedundancyOptions::new(ReceiverClass::A),
        StreamDescription::of(a)
            .media_clock(MediaClockKind::Direct { offset })
            .read_again_from(DescriptionSource::Sap {
                origin: IpAddr::V4(LO),
                session_id: a.session_id,
            }),
    )
    .expect("the session starts")
}

/// The ruling on the design's measured allowance (section 3.6): both legs
/// late (leg A 15 ms, leg B 20 ms after their packets are made, inside
/// Class A's 10 ms between them), the slower leg's measured transit with
/// the spare needs more than Class A's 20 ms. The allowance stays at
/// 20 ms, and that is said once.
#[test]
fn a_measured_need_beyond_the_allowance_is_capped_and_said_once() {
    judged(|| {
        if !can_run(false) {
            return;
        }
        let (a, b) = (
            timed_stream(group(34), 0, 7020),
            timed_stream(group(35), 0, 7020),
        );
        let session = start_timed(&a, &b);
        let stamping = Arc::new(Mutex::new(Stamping {
            offset: 0,
            ssrc: 0x5eed_0002,
            sequence_base: 1,
            quiet_until: 0,
            b_ssrc: None,
            a_cut: false,
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let to = [
            SocketAddrV4::new(a.destination, PORT),
            SocketAddrV4::new(b.destination, PORT),
        ];
        let sender = send_timed([LO, LO], to, [15, 20], stamping, stop.clone());
        std::thread::sleep(Duration::from_millis(1500));
        stop.store(true, Ordering::Relaxed);
        sender.join().unwrap();
        let mut cursor = 0;
        let capped: Vec<_> = session
            .events(&mut cursor)
            .into_iter()
            .filter_map(|e| match e {
                ReceiveEvent::NetworkAllowanceCapped {
                    needed_ns,
                    allowance_ns,
                } => Some((needed_ns, allowance_ns)),
                _ => None,
            })
            .collect();
        assert_eq!(capped.len(), 1, "{capped:?}");
        let (needed_ns, allowance_ns) = capped[0];
        println!("measured: the slower leg needs {needed_ns} ns; allowance {allowance_ns} ns");
        assert_eq!(allowance_ns, 20 * MS);
        // At least 20 ms of delay, the 5 ms spare, and part of the 1 ms
        // packet. Above, this machine's own delays in sending and reading,
        // which a loaded machine adds to the high-water (seen: 26 ms idle,
        // up to 39 ms with every core busy), so bounded at 60 ms.
        assert!((25 * MS..60 * MS).contains(&needed_ns), "{needed_ns}");
        assert!(
            (session.read_behind_frames() as i64) * 1000 / RATE as i64 == 20,
            "not raised: {}",
            session.read_behind_frames()
        );
    });
}

/// Design test 10: timed by "PTP", a sender restart at a new offset is
/// re-anchored once, from an announcement sent from leg A's source, while
/// leg B's copies (from another address) are the ones played. Without
/// `Reanchoring::set_senders` the announcement is not the sender's (the
/// address of the copies played is leg B's) and the stream stays held.
#[test]
fn timed_by_ptp_a_restart_is_reanchored_from_leg_as_announcement() {
    judged(|| {
        if !can_run(true) {
            return;
        }
        const OLD: u32 = 1_000;
        // Half a day of timestamps away: impossible at the old offset.
        const NEW: u32 = 0x7d00_0000;
        const SESSION: u64 = 2022_7010;
        let described = |destination, offset| timed_stream(destination, offset, SESSION);
        let (a, b) = (described(group(30), OLD), described(group(31), OLD));
        let session = start_timed(&a, &b);
        let stamping = Arc::new(Mutex::new(Stamping {
            offset: OLD,
            ssrc: 0x5eed_0001,
            sequence_base: 1000,
            quiet_until: 0,
            b_ssrc: None,
            a_cut: false,
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let to = [
            SocketAddrV4::new(a.destination, PORT),
            SocketAddrV4::new(b.destination, PORT),
        ];
        let sender = send_timed([LO, LO2], to, [5, 0], stamping.clone(), stop.clone());
        let wait = |done: &mut dyn FnMut() -> bool| {
            let until = Instant::now() + Duration::from_secs(10);
            while Instant::now() < until && !done() {
                std::thread::sleep(Duration::from_millis(20));
            }
            done()
        };
        assert!(wait(&mut || session.counts().packets > 500));
        assert!(session.anchor().read().playing);
        let (mut cursor, mut seen) = (0, Vec::new());

        // The sender restarts at the new offset: held, its packets impossible
        // at the old.
        {
            let mut stamp = stamping.lock().unwrap();
            stamp.offset = NEW;
            stamp.ssrc = stamp.ssrc.wrapping_add(0x1111);
            stamp.sequence_base = stamp.sequence_base.wrapping_add(20_000);
            stamp.quiet_until = local_now_ns() + 100 * MS;
        }
        assert!(wait(&mut || !session.anchor().read().playing));
        // And says so, announced from leg A's address.
        let announcer = net::open_sender(LO, 0, 0).unwrap();
        let text = described(a.destination, NEW).to_sdp();
        let announcement = sap::write(false, 0x7010, LO, &text);
        let reanchored = wait(&mut || {
            let _ = announcer.send_to(&announcement, (sap::MULTICAST, sap::PORT));
            seen.extend(session.events(&mut cursor));
            seen.iter()
                .any(|e| matches!(e, ReceiveEvent::Reanchored { offset: NEW, .. }))
        });
        std::thread::sleep(Duration::from_millis(500));
        seen.extend(session.events(&mut cursor));
        stop.store(true, Ordering::Relaxed);
        sender.join().unwrap();
        assert!(reanchored, "{seen:?}");
        let reanchors = seen
            .iter()
            .filter(|e| matches!(e, ReceiveEvent::Reanchored { .. }))
            .count();
        assert_eq!(reanchors, 1, "{seen:?}");
        // Whether the allowance is said to be capped is not asserted here:
        // leg A is 5 ms late, and a loaded machine's own delays reach the
        // high-water (seen: 33 ms with every core busy). The unit test
        // `the_allowance_is_judged_again_once_timed_by_ptp_again` covers a
        // need within the allowance.
        // The sender's pause at its restart is no leg's silence.
        assert!(
            !seen
                .iter()
                .any(|e| matches!(e, ReceiveEvent::LegSilent { .. })),
            "{seen:?}"
        );
        assert!(session.anchor().read().playing);
        assert_eq!(session.anchor().read().offset, NEW);
        // Leg B's copies were the ones played: the announcement's address
        // was not theirs.
        let (la, lb) = (
            session.leg_counts(0).unwrap(),
            session.leg_counts(1).unwrap(),
        );
        assert!(lb.first > 10 * la.first.max(1), "{la:?} {lb:?}");
    });
}

#[test]
fn legs_that_do_not_agree_or_cannot_be_told_apart_are_refused() {
    let a = stream("pair", group(32));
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
    refused(&[Leg::new(LO, &a)], ReceiverClass::A, "1 legs given");
    let mut other = stream("pair", group(33));
    other.channels = 8;
    refused(
        &[Leg::new(LO, &a), Leg::new(LO, &other)],
        ReceiverClass::A,
        "channels",
    );
    let mut other = stream("pair", group(33));
    other.frames_per_packet = 6;
    refused(
        &[Leg::new(LO, &a), Leg::new(LO, &other)],
        ReceiverClass::A,
        "packet time",
    );
    refused(
        &[Leg::new(LO, &a), Leg::new(LO, &a)],
        ReceiverClass::A,
        "no sources that tell them apart",
    );
    refused(
        &[Leg::new(LO, &a), Leg::new(LO, &stream("pair", group(33)))],
        ReceiverClass::C,
        "not received yet",
    );
    // Two unicast legs on one port, one to an address not this
    // machine's: its packets could not be told from the other's.
    let elsewhere = Ipv4Addr::new(192, 0, 2, 1);
    refused(
        &[
            Leg::new(LO, &stream_on("unicast", LO, 5015)),
            Leg::new(LO, &stream_on("unicast", elsewhere, 5015)),
        ],
        ReceiverClass::A,
        "cannot be told from another leg",
    );
    // Two unicast legs to one address and port, even from sources that
    // differ: the system, not the source, picks the socket.
    let one = stream_on("unicast", LO, 5016);
    refused(
        &[
            Leg::new(LO, &one).only_from(LO),
            Leg::new(LO, &one).only_from(LO2),
        ],
        ReceiverClass::A,
        "cannot be told apart, even by their sources",
    );
    // A unicast leg described as sent to 0.0.0.0 binds every address:
    // with another leg on its port, refused, either way round.
    let any = stream_on("unicast", Ipv4Addr::UNSPECIFIED, 5017);
    for legs in [
        [
            Leg::new(LO, &any),
            Leg::new(LO, &stream_on("unicast", LO, 5017)),
        ],
        [
            Leg::new(LO, &stream("pair", group(40))),
            Leg::new(LO, &stream_on("unicast", Ipv4Addr::UNSPECIFIED, PORT)),
        ],
    ] {
        refused(&legs, ReceiverClass::A, "0.0.0.0");
    }
}

/// Sends for `ms`, each ms what `what` gives of it: the path, from which of
/// `from`, the SSRC and the packet's number; and calls `each` after it.
fn send_each_ms(
    to: [SocketAddrV4; 2],
    from: &[Ipv4Addr],
    ms: u32,
    what: impl Fn(u32) -> Vec<(usize, usize, u32, u32)>,
    mut each: impl FnMut(u32),
) {
    let sockets: Vec<_> = from
        .iter()
        .map(|from| net::open_sender(*from, 0, 0).unwrap())
        .collect();
    let start = Instant::now();
    for tick in 0..ms {
        let due = start + Duration::from_millis(tick as u64);
        while Instant::now() < due {
            std::thread::sleep(Duration::from_micros(200));
        }
        late_by(due.elapsed());
        for (path, from, ssrc, number) in what(tick) {
            let mut packet = Vec::new();
            Packetizer::new(PT, Encoding::L24, CHANNELS, ssrc, number as u16).packet(
                number.wrapping_mul(FRAMES),
                &samples(number),
                &mut packet,
            );
            let _ = sockets[from].send_to(&packet, to[path]);
        }
        each(tick);
    }
}

/// The device gets another address and says so: its description, read again,
/// has other source filters, for both paths at once or one after the other. It
/// is played from there, also restarted on the second path alone, and nobody
/// is called a stranger; another device that sends to both groups is not heard.
#[test]
fn a_filter_read_again_lets_the_device_in_from_its_new_address() {
    judged(|| {
        const LO3: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 3);
        if !can_run(true) {
            return;
        }
        for (n, second) in [(71, 3_500), (73, 6_500)] {
            let groups = [group(n), group(n + 1)];
            let id = 73_000 + n as u64;
            let text = |version: u32, sources: [Ipv4Addr; 2]| {
                let mut text = format!(
                    "v=0\r\no=- {id} {version} IN IP4 {LO}\r\ns=Again\r\nt=0 0\r\n\
                     a=group:DUP A B\r\n"
                );
                for ((group, source), mid) in groups.iter().zip(sources).zip(["A", "B"]) {
                    text += &format!(
                        "m=audio {PORT} RTP/AVP 97\r\nc=IN IP4 {group}/0\r\n\
                         a=source-filter: incl IN IP4 {group} {source}\r\n\
                         a=rtpmap:97 L24/48000/2\r\na=ptime:1\r\na=mediaclk:sender\r\n\
                         a=ts-refclk:local\r\na=mid:{mid}\r\n"
                    );
                }
                text
            };
            let sdp = Sdp::parse(&text(1, [LO, LO])).unwrap();
            let dup = sdp.duplicates().remove(0).expect("a DUP group");
            let legs: Vec<Leg> = dup
                .streams()
                .iter()
                .map(|stream| Leg::from_sdp(LO, &sdp, stream))
                .collect();
            let session = ReceiveSession::start_redundant(
                &legs,
                ReceiveClock::Ptp(None),
                ReceiveOptions::default(),
                RedundancyOptions::new(ReceiverClass::A),
                StreamDescription::of(&legs[0].stream)
                    .media_clock(MediaClockKind::Sender)
                    .read_again_from(DescriptionSource::Sap {
                        origin: IpAddr::V4(LO),
                        session_id: id,
                    }),
            )
            .unwrap();
            let announcer = net::open_sender(LO, 0, 0).unwrap();
            // At 4, 9 and 14 s.
            let mut played = Vec::new();
            send_each_ms(
                groups.map(|group| SocketAddrV4::new(group, PORT)),
                &[LO, LO2, LO3],
                14_000,
                |ms| {
                    let (ssrc, number) = match ms {
                        0..3_000 => (7, ms),
                        3_000..11_000 => (8, ms + 777),
                        _ => (10, ms + 30_000),
                    };
                    let mut packets = vec![(0, 1, 9, ms + 5_000), (1, 1, 9, ms + 5_000)];
                    for (path, back) in [(0, 3_500), (1, second)] {
                        let cut = path == 0 && ms >= 9_000;
                        if ms < 3_000 {
                            packets.push((path, 0, ssrc, number));
                        } else if ms >= back && !cut {
                            packets.push((path, 2, ssrc, number));
                        }
                    }
                    packets
                },
                |ms| {
                    if ms >= 3_200 && ms % 100 == 0 {
                        let (version, other) = match ms >= second - 300 {
                            true => (3, LO3),
                            false => (2, LO),
                        };
                        let text = text(version, [LO3, other]);
                        let message = sap::write(false, version as u16, LO, &text);
                        let _ = announcer.send_to(&message, (sap::MULTICAST, sap::PORT));
                    }
                    if ms == 8_000 {
                        assert!([0, 1].iter().all(|&leg| !session.follow_sender(leg, LO2)));
                    }
                    if [3_999, 8_999, 13_999].contains(&ms) {
                        played.push(session.counts().packets);
                    }
                },
            );
            // Not more missing than a restart takes, or a busy machine.
            assert!(played[1] - played[0] > 4_800, "{second}: {played:?}");
            assert!(played[2] - played[1] > 4_700, "{second}: {played:?}");
            for leg in [0, 1] {
                assert_eq!(session.leg_counts(leg).unwrap().strangers, 0);
                assert_eq!(session.leg_senders(leg).unwrap().playing, Some(LO3));
            }
        }
    });
}

/// Loss on both paths, each cut for two seconds and back, and the sender
/// restarted on the path that is left: as before addresses were looked at,
/// from one address or two, the paths 4 and 9 ms apart.
#[test]
fn a_pair_with_losses_and_cuts_has_no_strangers() {
    judged(|| {
        if !can_run(true) {
            return;
        }
        for (n, apart, second) in [(75, 4, LO), (77, 9, LO), (79, 4, LO2), (81, 9, LO2)] {
            let legs = [n, n + 1].map(|n| Leg::new(LO, &stream("cuts", group(n))));
            let Some(mut pair) = Pair::start(legs, [LO, second]) else {
                return;
            };
            let sent = |path: u32, ms: u32| {
                let cut = match path {
                    0 => (2_000..4_000).contains(&ms) || ms >= 8_000,
                    _ => (5_000..7_000).contains(&ms),
                };
                let lost = ms % 50 == 7 + 20 * path || ms % 97 == 31 + path;
                (!cut && !lost).then_some(if ms < 9_000 {
                    (7, ms)
                } else {
                    (8, ms + 40_000)
                })
            };
            let (end, to) = (11_000, [pair.sends[0].1, pair.sends[1].1]);
            send_each_ms(
                to,
                &[LO, second],
                end + apart,
                |ms| {
                    let first = Some(ms).filter(|ms| *ms < end).and_then(|ms| sent(0, ms));
                    let later = ms.checked_sub(apart).and_then(|ms| sent(1, ms));
                    let first = first.map(|(ssrc, number)| (0, 0, ssrc, number));
                    let later = later.map(|(ssrc, number)| (1, 1, ssrc, number));
                    first.into_iter().chain(later).collect()
                },
                |_| {},
            );
            std::thread::sleep(Duration::from_millis(50));
            let due = (0..end).filter(|&ms| sent(0, ms).or(sent(1, ms)).is_some());
            let (due, counts) = (due.count() as u64, pair.session.counts());
            // The restart takes 50 packets of a path to follow, and as many of the receiver.
            assert!(counts.packets + 130 > due, "{due}: {counts:?}");
            assert_eq!(counts.ssrc_changes, 1);
            let strangers = pair.legs().map(|leg| leg.strangers);
            assert_eq!(strangers, [0, 0]);
            let events = pair.take_events();
            assert!(
                !events.iter().any(|event| matches!(
                    event,
                    ReceiveEvent::StrangerRefused { .. } | ReceiveEvent::OnlyStrangers { .. }
                )),
                "{events:?}"
            );
        }
    });
}
