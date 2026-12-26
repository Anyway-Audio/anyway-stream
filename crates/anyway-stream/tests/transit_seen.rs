// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! A stream whose description says only that its time is traceable is
//! accepted whatever its sender's clock is: how long its packets were under
//! way by our clock tells one on our time from one on another. On loopback,
//! with a time to live of 0; the clock is the test's own, not PTP.

use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyway_stream::clock::{ClockModel, ClockSource, MediaClock};
use anyway_stream::net::{self, local_now_ns};
use anyway_stream::proto::pcm::Encoding;
use anyway_stream::proto::sdp::{RefClock, StreamInfo};
use anyway_stream::receive_session::{
    OnSyncFailure, ReceiveClock, ReceiveOptions, ReceiveSession, ReceiveTarget, StreamDescription,
    TransitSeen,
};
use anyway_stream::sender::Packetizer;

const LO: Ipv4Addr = Ipv4Addr::LOCALHOST;
const MS: i64 = 1_000_000;

struct Ours(ClockModel);

impl ClockSource for Ours {
    fn clock(&self) -> Option<ClockModel> {
        Some(self.0)
    }

    fn try_clock(&self) -> Option<Option<ClockModel>> {
        Some(Some(self.0))
    }
}

/// What a session says of a sender whose clock is `off_ns` ahead of ours.
fn seen_of(group: Ipv4Addr, off_ns: i64, stream_clock: bool) -> Option<TransitSeen> {
    session_told(group, &[(1_500, off_ns)], stream_clock).0
}

/// All that a session tells of a sender that starts anew, as another
/// source, for each of `runs`: so many packets of 1 ms, its clock so far
/// ahead of ours.
fn told_of(group: Ipv4Addr, runs: &[(u64, i64)]) -> Vec<TransitSeen> {
    session_told(group, runs, false).1
}

/// The last thing told, and every different one.
fn session_told(
    group: Ipv4Addr,
    runs: &[(u64, i64)],
    stream_clock: bool,
) -> (Option<TransitSeen>, Vec<TransitSeen>) {
    let stream = StreamInfo {
        name: "programme".to_string(),
        origin: LO,
        session_id: 1,
        session_version: 1,
        destination: group,
        port: 5004,
        ttl: 0,
        payload_type: 97,
        encoding: Encoding::L24,
        sample_rate: 48_000,
        channels: 1,
        frames_per_packet: 48,
        ref_clock: RefClock::PtpTraceable,
        media_clock_offset: Some(0),
        source: None,
    };
    let clock = ClockModel::fixed(local_now_ns(), 1_700_000_000 * 1_000 * MS);
    let mut options = ReceiveOptions::default();
    options.on_sync_failure = OnSyncFailure::Report;
    options.stream_clock = stream_clock;
    let session = ReceiveSession::start_with(
        ReceiveTarget::one(LO, &stream),
        ReceiveClock::Host(Arc::new(Ours(clock))),
        options,
        StreamDescription::of(&stream),
    )
    .expect("a session on loopback");
    let media = MediaClock {
        sample_rate: 48_000,
        offset: 0,
    };
    let sender = net::open_sender(LO, 0, 0).unwrap();
    let mut told: Vec<TransitSeen> = Vec::new();
    for (ssrc, &(packets, off_ns)) in (7..).zip(runs) {
        let mut packetizer = Packetizer::new(97, Encoding::L24, 1, ssrc, 0);
        let start = Instant::now();
        let mut timestamp = media.timestamp_at(clock.ptp_ns(local_now_ns()) + off_ns);
        for k in 1..=packets {
            let mut packet = Vec::new();
            packetizer.packet(timestamp, &[0.1; 48], &mut packet);
            timestamp = timestamp.wrapping_add(48);
            let due = start + Duration::from_millis(k);
            std::thread::sleep(due.saturating_duration_since(Instant::now()));
            // Not there on some systems while nobody has joined: no failure.
            let _ = sender.send_to(&packet, (group, 5004));
            let seen = session.transit_seen();
            told.extend(seen.filter(|seen| told.last() != Some(seen)));
        }
    }
    std::thread::sleep(Duration::from_millis(50));
    (session.transit_seen(), told)
}

#[test]
fn a_traceable_sender_on_another_clock_is_told_by_its_packets_transit() {
    let group = |last| Ipv4Addr::new(239, 69, 250, last);
    let ours = seen_of(group(101), 0, false).expect("a second's packets");
    println!("measured, on our clock: {ours:?}");
    assert!(ours.packets > 800);
    // The least is what the load of the machine does not move: 1 ms for
    // the packet, and a little.
    assert!((0..8 * MS).contains(&ours.least_ns), "{ours:?}");
    assert!(ours.most_ns >= ours.least_ns);

    for (last, off_ns) in [(102, -50 * MS), (103, 3_000 * MS), (104, -40_000 * MS)] {
        let seen = seen_of(group(last), off_ns, false).expect("a second's packets");
        println!("measured, {off_ns} ns ahead: {seen:?}");
        // Ahead by so much: under way for as much less.
        let least = seen.least_ns + off_ns;
        assert!((0..8 * MS).contains(&least), "{off_ns}: {seen:?}");
    }

    // Timed from its own packets it says nothing of clocks.
    assert_eq!(seen_of(group(105), 0, true), None);
}

/// A sender that starts again 400 ms behind within a second: no second is
/// told that mixes what was before with what comes after.
#[test]
fn a_restart_within_a_second_is_not_told_as_a_spread() {
    let told = told_of(
        Ipv4Addr::new(239, 69, 250, 106),
        &[(1_500, 0), (2_600, -400 * MS)],
    );
    println!("measured, over a restart: {told:?}");
    for seen in &told {
        assert!(seen.most_ns - seen.least_ns < 200 * MS, "{seen:?}");
    }
    assert!(told.first().unwrap().least_ns < 200 * MS);
    assert!(told.last().unwrap().least_ns >= 400 * MS);
}

/// A sender so far off that nothing is played of it goes on being told of,
/// every second: that is when it is asked.
#[test]
fn a_sender_that_is_not_played_goes_on_being_told_of() {
    let told = told_of(Ipv4Addr::new(239, 69, 250, 107), &[(4_500, 3_000 * MS)]);
    println!("measured, 3 s ahead: {told:?}");
    assert!(told.len() >= 3);
    assert!(told.iter().all(|seen| seen.most_ns < -2_000 * MS));
}
