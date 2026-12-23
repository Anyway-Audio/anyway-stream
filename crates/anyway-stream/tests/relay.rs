// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! A received stream sent on, whole: a stream sent, received, its channels
//! relayed into another stream, and that one received, all on loopback and
//! timed by one PTP service.
//!
//! Built only with the `test-hooks` feature, ignored by default, and does
//! nothing unless `ANYWAY_STREAM_PTP_TESTS=1`. Loopback only, on a group
//! and ports that are not PTP's:
//!
//! ```sh
//! cargo test -p anyway-stream --features test-hooks --test relay --no-run
//! unshare -rn sh -c 'ip link set lo up; ip route add 224.0.0.0/4 dev lo; \
//!   ANYWAY_STREAM_PTP_TESTS=1 cargo test -p anyway-stream \
//!   --features test-hooks --test relay -- --ignored --nocapture'
//! ```

#[path = "../src/env_alias.rs"]
mod env_alias;

use std::hint::black_box;
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyway_stream::anchor::AnchorWriter;
use anyway_stream::clock::{ClockModel, MediaClock};
use anyway_stream::net::LinkKind;
use anyway_stream::ordinary_clock::Role;
use anyway_stream::proto::sdp::StreamInfo;
use anyway_stream::ptp_service::{PtpConfig, PtpService, TestNetwork};
use anyway_stream::receive_session::{ReceiveOptions, ReceiveSession};
use anyway_stream::relay::{relay, Tap, TapError};
use anyway_stream::ring::{ring, ChannelSet};
use anyway_stream::send_session::{PacketSource, SendConfig, SendSession};

const DOMAIN: u8 = 110;
const PACKET: usize = 48;
/// The relay's shift: 8 ms.
const SHIFT: u32 = 384;

/// Each sample says which media frame and channel it is: a 24-bit value,
/// so that L24 carries it exactly, never zero.
struct Numbered(usize);

fn sample(frame: u32, channel: usize) -> f32 {
    ((frame % 1_000_003) * 8 + channel as u32 + 1) as f32 / 8_388_608.0
}

impl PacketSource for Numbered {
    fn fill(&mut self, frame: i64, _: &ClockModel, _: &MediaClock, out: &mut [f32]) -> i64 {
        for (i, row) in out.chunks_exact_mut(self.0).enumerate() {
            for (channel, s) in row.iter_mut().enumerate() {
                *s = sample((frame + i as i64) as u32, channel);
            }
        }
        frame
    }
}

/// Sends `source` from a thread of its own until `stop`; gives the stream.
fn sending(
    name: &str,
    group: Ipv4Addr,
    channels: u16,
    ptp: &Arc<PtpService>,
    mut source: impl PacketSource + Send + 'static,
    stop: &Arc<AtomicBool>,
) -> (StreamInfo, std::thread::JoinHandle<()>) {
    let mut config = SendConfig::new(name, channels);
    config.destination = Some(group);
    config.port = 5271;
    config.domain = DOMAIN;
    let model = ptp.clock().expect("the clock serves");
    let mut session =
        SendSession::open(Ipv4Addr::LOCALHOST, config, Some(ptp.clone()), model).unwrap();
    let stream = session.stream().clone();
    let stopping = stop.clone();
    let thread = std::thread::spawn(move || {
        while !stopping.load(Ordering::Relaxed) {
            session.send_next(&mut source);
        }
    });
    (stream, thread)
}

fn until(what: &str, seconds: u64, mut done: impl FnMut() -> bool) {
    let began = Instant::now();
    while !done() {
        assert!(began.elapsed() < Duration::from_secs(seconds), "{what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
#[ignore = "PTP on loopback; set ANYWAY_STREAM_PTP_TESTS=1 and pass --ignored"]
fn a_received_stream_is_sent_on_with_its_samples_and_its_timestamps_shifted() {
    if !env_alias::var("ANYWAY_STREAM_PTP_TESTS").is_ok_and(|v| v == "1") {
        eprintln!("skipped: set ANYWAY_STREAM_PTP_TESTS=1 to run");
        return;
    }
    let network = TestNetwork {
        group: Ipv4Addr::new(239, 255, 80, 15),
        event_port: 47_531,
        general_port: 47_532,
        link: Some(LinkKind::Wired),
    };
    let ptp =
        PtpService::start_for_test(Ipv4Addr::LOCALHOST, PtpConfig::prefer(DOMAIN, 100), network)
            .expect("a clock on loopback");
    let ptp = Arc::new(ptp);
    until("the clock never served", 30, || {
        ptp.status().role == Role::Master && ptp.clock().is_some()
    });
    let stop = Arc::new(AtomicBool::new(false));
    let receive = |stream: &StreamInfo, ptp: Option<Arc<PtpService>>| {
        let mut options = ReceiveOptions::default();
        options.stream_clock = ptp.is_none();
        ReceiveSession::start(Ipv4Addr::LOCALHOST, stream, ptp, options).expect("joined")
    };

    // A stream of three channels; its last two are sent on, swapped.
    let first = Ipv4Addr::new(239, 69, 250, 221);
    let (stream, sent) = sending("the source", first, 3, &ptp, Numbered(3), &stop);
    let source = receive(&stream, Some(ptp.clone()));
    let (carried, control) = relay(2, SHIFT).unwrap();
    control
        .set(vec![
            Some(source.tap(2).unwrap()),
            Some(source.tap(1).unwrap()),
        ])
        .unwrap();
    assert_eq!(
        source.tap(3).unwrap_err(),
        TapError::NoChannel {
            asked: 3,
            channels: 3
        }
    );
    // Nobody else has to say that they are used: with no output that plays
    // the stream, what is kept are the two that are sent on.
    assert_eq!(source.used_channels(), ChannelSet::of([0, 1, 2]));
    source.use_channels(ChannelSet::NONE).unwrap();
    assert_eq!(source.used_channels(), ChannelSet::of([1, 2]));
    // Timed by its own packets, it cannot be.
    let by_itself = receive(&stream, None);
    assert_eq!(by_itself.tap(0).unwrap_err(), TapError::NotPtp);
    drop(by_itself);

    let second = Ipv4Addr::new(239, 69, 250, 222);
    // A stream of other channels is refused, in words.
    let mut wide = SendConfig::new("too wide", 4);
    wide.destination = Some(Ipv4Addr::new(239, 69, 250, 223));
    wide.port = 5271;
    wide.domain = DOMAIN;
    let model = ptp.clock().unwrap();
    let wide = SendSession::open(Ipv4Addr::LOCALHOST, wide, Some(ptp.clone()), model).unwrap();
    let refused = wide.accepts(&carried).unwrap_err().to_string();
    assert!(
        refused.contains("2 channels") && refused.contains("stream 4"),
        "{refused}"
    );
    drop(wide);

    let (line, sent_on) = sending("the line", second, 2, &ptp, carried, &stop);
    let heard = receive(&line, Some(ptp.clone()));
    let mut reader = heard.reader();
    until("the line never came", 10, || reader.head().is_some());
    let began = reader.head().unwrap();
    until("two seconds of the line", 10, || {
        reader.head().unwrap().wrapping_sub(began) as i32 >= 96_000
    });
    // The last half second of it (the ring holds two thirds of one): every
    // sample is the source's, 384 frames on.
    let from = reader.head().unwrap().wrapping_sub(24_000);
    let mut audio = vec![0.0f32; 24_000 * 2];
    reader.read(from, &mut audio);
    let wrong = audio
        .as_chunks::<2>()
        .0
        .iter()
        .enumerate()
        .filter(|(i, row)| {
            let at = from.wrapping_add(*i as u32).wrapping_sub(SHIFT);
            **row != [sample(at, 2), sample(at, 1)]
        })
        .count();
    let counts = control.counts();
    eprintln!("{wrong} of 24,000 frames differ; {counts:?}");
    // A machine that holds a thread up for over 7 ms loses a packet or two,
    // and says so: silence, with a ramp either side.
    let missing = counts[0].late + counts[0].not_held;
    assert!(wrong == 0 || missing > 0, "{wrong} wrong, and none missing");
    assert!(wrong < 2_400, "{wrong} frames without audio");
    assert_eq!(counts[0].lost, 0);

    // Sent on no more, they are let go of.
    let other = source.tap(0).unwrap();
    control.set(vec![Some(other), None]).unwrap();
    until("the taps before were never let go of", 5, || {
        control.collect();
        source.used_channels() == ChannelSet::of([0])
    });

    // The source ends: its tap is silent, and the line goes on.
    drop(source);
    std::thread::sleep(Duration::from_millis(300));
    let from = reader.head().unwrap().wrapping_sub(PACKET as u32 * 20);
    let mut audio = vec![1.0f32; PACKET * 20 * 2];
    reader.read(from, &mut audio);
    assert!(audio.iter().all(|s| *s == 0.0));
    let head = reader.head().unwrap();
    until("the line ended with its source", 5, || {
        reader.head().unwrap() != head
    });
    stop.store(true, Ordering::Relaxed);
    sent.join().unwrap();
    sent_on.join().unwrap();
}

/// What a packet of 8 channels, each a channel of another stream of 8,
/// costs the send thread. Measures, and checks nothing: run it alone in a
/// release build (`--ignored --nocapture the_cost`).
#[test]
#[ignore = "measures; run alone in a release build"]
fn the_cost_of_a_relayed_packet() {
    let (mut source, control) = relay(8, SHIFT).unwrap();
    let mut held = Vec::new();
    let taps = (0..8u16)
        .map(|n| {
            let (mut writer, reader) = ring(8, 65_536);
            for packet in 0..1_000u32 {
                writer.put(packet * PACKET as u32, &[0.25; PACKET * 8]);
            }
            let anchor = AnchorWriter::new(0);
            let tap = Tap::of_ring_for_test(reader, anchor.reader(), n);
            held.push((writer, anchor));
            Some(tap)
        })
        .collect();
    control.set(taps).unwrap();
    // Something new from each: until then a new tap is silent.
    for (writer, _) in &mut held {
        writer.put(48_000, &[0.25; PACKET * 8]);
    }
    let model = ClockModel::fixed(0, 0);
    let media = MediaClock {
        sample_rate: 48_000,
        offset: 0,
    };
    let mut out = [0.0f32; PACKET * 8];
    let mut runs: Vec<f64> = (0..7)
        .map(|_| {
            let began = Instant::now();
            for n in 0..100_000i64 {
                // Within the time a stream that brings nothing counts as
                // running, so that it is audio that is copied.
                let frame = 4_800 + (n % 100) * PACKET as i64;
                source.fill(frame, &model, &media, black_box(&mut out));
            }
            began.elapsed().as_nanos() as f64 / 100_000.0
        })
        .collect();
    runs.sort_by(f64::total_cmp);
    let counts = control.counts();
    assert!(counts.iter().all(|c| c.audio > 33_000_000), "{counts:?}");
    println!("8 channels from 8 streams of 8: {:.0} ns a packet", runs[3]);
}
