// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! SMPTE ST 2022-7:2019 clause 7, class B: a stream received on two legs
//! 50 ms apart and played, on loopback only. The delay comes from the
//! class, and a cut of the faster leg is filled by the slower.
//!
//! One thread is both networks and the player, so the legs are 50 ms apart
//! and the player 60 ms behind only while its milliseconds last one: see
//! [`Ticks`]. The receiving thread then has 10 ms for a packet of the slower
//! leg. A run that fails while a thread waited longer than that for a
//! processor is not judged ([`judged`]).

use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyway_stream::net;
use anyway_stream::proto::pcm::Encoding;
use anyway_stream::proto::sdp::{RefClock, StreamInfo};
use anyway_stream::receive_session::{
    Leg, ReceiveClock, ReceiveOptions, ReceiveSession, ReceiverClass, RedundancyOptions,
    StreamDescription,
};
use anyway_stream::sender::Packetizer;

/// The library has it with `test-hooks` only, and CI runs this test without.
#[allow(dead_code)]
#[path = "../src/judged.rs"]
mod judged;

const LO: Ipv4Addr = Ipv4Addr::LOCALHOST;
const FRAMES: u32 = 48;
/// Class B's (table 1): how far leg B is behind leg A, in 1 ms packets.
const APART: u32 = 50;

fn stream(group: Ipv4Addr) -> StreamInfo {
    StreamInfo {
        name: "class b".into(),
        origin: LO,
        session_id: 1,
        session_version: 1,
        destination: group,
        port: 47_122,
        ttl: 0,
        payload_type: 97,
        encoding: Encoding::L24,
        sample_rate: 48_000,
        channels: 2,
        frames_per_packet: FRAMES,
        ref_clock: RefClock::Local,
        media_clock_offset: Some(0),
        source: None,
    }
}

/// Packet `i`'s audio: never silent, exact in 24 bits, another for each.
fn samples(i: u32) -> Vec<f32> {
    (0..FRAMES as usize * 2)
        .map(|j| 0.25 + ((i as usize * 7 + j) % 4096) as f32 / 8192.0)
        .collect()
}

/// Milliseconds that each last at least one, however late this thread runs:
/// the time lost moves all that follows. Making it up would send a packet and
/// play it in the same moment, 10 ticks but no time apart, and find it missing
/// because the test was late, not the receiver. The wait is no sleep, since a
/// machine may end each of those many milliseconds late.
struct Ticks {
    last: Instant,
}

impl Ticks {
    fn next(&mut self) {
        while self.last.elapsed() < Duration::from_millis(1) {
            std::thread::yield_now();
        }
        self.last = Instant::now();
    }
}

/// The packets played that were not there, of 1,200, leg A cut for 400
/// from packet 400, played at `class`'s allowance.
fn gaps(class: ReceiverClass, last_octet: u8) -> Option<(Vec<u32>, String)> {
    let streams = [1, 2].map(|leg| stream(Ipv4Addr::new(239, 69, 251, last_octet + leg)));
    let options = RedundancyOptions::new(class);
    let allowance = options.network_allowance_ms() as u32;
    let session = match ReceiveSession::start_redundant(
        &[Leg::new(LO, &streams[0]), Leg::new(LO, &streams[1])],
        ReceiveClock::Ptp(None),
        ReceiveOptions::default(),
        options,
        StreamDescription::of(&streams[0]),
    ) {
        Ok(session) => session,
        Err(error) => {
            eprintln!("cannot receive on loopback here ({error}): skipped");
            return None;
        }
    };
    let mut packetizer = Packetizer::new(97, Encoding::L24, 2, 0x2022_000b, 7);
    let packets: Arc<Vec<Vec<u8>>> = Arc::new(
        (0..1_200)
            .map(|i| {
                let mut out = Vec::new();
                packetizer.packet(i * FRAMES, &samples(i), &mut out);
                out
            })
            .collect(),
    );
    let sockets = streams
        .each_ref()
        .map(|s| (net::open_sender(LO, 0, 0).unwrap(), (s.destination, s.port)));
    let count = packets.len() as u32;
    let mut reader = session.reader();
    let mut gaps = Vec::new();
    let mut ticks = Ticks {
        last: Instant::now(),
    };
    for tick in 0..count + allowance.max(APART) + 1 {
        ticks.next();
        if tick < count && !(400..800).contains(&tick) {
            let (socket, to) = &sockets[0];
            socket.send_to(&packets[tick as usize], to).unwrap();
        }
        if let Some(i) = tick.checked_sub(APART).filter(|i| *i < count) {
            let (socket, to) = &sockets[1];
            socket.send_to(&packets[i as usize], to).unwrap();
        }
        // The player, the class's allowance behind leg A.
        if let Some(i) = tick.checked_sub(allowance).filter(|i| *i < count) {
            let mut out = vec![0f32; FRAMES as usize * 2];
            reader.mark_played((i + 1) * FRAMES);
            reader.read(i * FRAMES, &mut out);
            if out.iter().all(|s| *s == 0.0) {
                gaps.push(i);
            } else {
                assert_eq!(out, samples(i), "packet {i}");
            }
        }
    }
    Some((gaps, format!("{:?}", session.counts())))
}

#[test]
fn legs_50_ms_apart_play_through_a_cut_of_the_faster_in_class_b_only() {
    judged::judged(cut_of_the_faster);
}

fn cut_of_the_faster() {
    let Some((missing, counts)) = gaps(ReceiverClass::B, 10) else {
        return;
    };
    eprintln!("class B: {} missing", missing.len());
    // A few may come late where a thread is not run in time.
    assert!(missing.len() <= 5, "class B: {missing:?} {counts}");
    let Some((missing, _)) = gaps(ReceiverClass::A, 20) else {
        return;
    };
    // Class A plays before leg B's copies come: the cut is heard.
    assert!(missing.len() >= 390, "class A: {} missing", missing.len());
}
