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
    let mut packetizer = Packetizer::new(97, Encoding::L24, 1, 7, 0);
    let start = Instant::now();
    let mut timestamp = media.timestamp_at(clock.ptp_ns(local_now_ns()) + off_ns);
    for k in 1..=1_500 {
        let mut packet = Vec::new();
        packetizer.packet(timestamp, &[0.1; 48], &mut packet);
        timestamp = timestamp.wrapping_add(48);
        let due = start + Duration::from_millis(k);
        std::thread::sleep(due.saturating_duration_since(Instant::now()));
        // Not there on some systems while nobody has joined: no failure.
        let _ = sender.send_to(&packet, (group, 5004));
    }
    std::thread::sleep(Duration::from_millis(50));
    session.transit_seen()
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
