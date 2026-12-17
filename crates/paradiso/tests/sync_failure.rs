// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Synchronisation failure (AES67-2023 clause 8.2, PICS 8.2-6), end to end
//! through a receiving session on the loopback interface only: a stream
//! timed by "PTP" whose sender's clock runs at another rate is found out,
//! said, counted, and by default played from its own packets with the
//! clock that followed it all along; asked, it is played by PTP again.
//!
//! "PTP" here is a host clock ([`ReceiveClock::Host`]) made to run 200 ppm
//! fast of this machine's clock, which the sender stamps by: what is tested
//! is the session's wiring, not PTP (the detector's own tests, in
//! `sync_watch`, cover the rates, steps, relocks and noisy locks by
//! simulation). A failure needs a full history of 120 s, so this takes
//! about two minutes of real time and is left out of the usual run:
//! `cargo test -p paradiso --test sync_failure -- --ignored`.

use std::net::{Ipv4Addr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use paradiso::anchor::ReceiveEvent;
use paradiso::clock::{ClockModel, MediaClock};
use paradiso::net::{self, local_now_ns};
use paradiso::proto::pcm::Encoding;
use paradiso::proto::ptp::ClockIdentity;
use paradiso::proto::rtp::RtpHeader;
use paradiso::proto::sdp::{RefClock, StreamInfo};
use paradiso::receive_session::{
    OnSyncFailure, ReceiveClock, ReceiveOptions, ReceiveSession, ReceiveTarget, StreamDescription,
    Timing, Why,
};
use paradiso::stream_clock::SharedStreamClock;

const RATE: u32 = 48_000;
const PACKET: i64 = 48;
/// How much faster the receiver's "PTP" runs than the sender's clock.
const DRIFT: f64 = 200e-6;

/// Sends L24 stereo 1 ms packets to 127.0.0.1:`port` in real time, each
/// stamped with the frame this machine's clock had at its first sample.
struct Sender {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Sender {
    fn start(port: u16) -> Sender {
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("a sender socket");
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let stop = stop.clone();
            std::thread::spawn(move || {
                let media = MediaClock {
                    sample_rate: RATE,
                    offset: 0,
                };
                let mut frame = media.frame(local_now_ns()) / PACKET * PACKET;
                let mut packet = vec![0u8; 12 + PACKET as usize * 2 * 3];
                let mut sequence = 0u16;
                while !stop.load(Ordering::Relaxed) {
                    net::sleep_until(media.ptp_ns(frame + PACKET));
                    RtpHeader {
                        marker: false,
                        payload_type: 97,
                        sequence,
                        timestamp: frame as u32,
                        ssrc: 0x5eed_5f00 + port as u32,
                    }
                    .write(&mut packet);
                    let _ = socket.send_to(&packet, (Ipv4Addr::LOCALHOST, port));
                    sequence = sequence.wrapping_add(1);
                    frame += PACKET;
                }
            })
        };
        Sender {
            stop,
            thread: Some(thread),
        }
    }
}

impl Drop for Sender {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Two UDP ports free on loopback just now, chosen by the system (from
/// its ephemeral range, never 5353), held together so they differ.
fn free_ports() -> (u16, u16) {
    let bind = || UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("a free port");
    let (a, b) = (bind(), bind());
    let port = |s: &UdpSocket| s.local_addr().expect("its address").port();
    (port(&a), port(&b))
}

fn stream(port: u16) -> StreamInfo {
    StreamInfo {
        name: "drifting".to_string(),
        origin: Ipv4Addr::LOCALHOST,
        session_id: 77,
        session_version: 1,
        destination: Ipv4Addr::LOCALHOST,
        port,
        ttl: 0,
        payload_type: 97,
        encoding: Encoding::L24,
        sample_rate: RATE,
        channels: 2,
        frames_per_packet: PACKET as u32,
        ref_clock: RefClock::Ptp {
            grandmaster: ClockIdentity([0x00, 0x11, 0x22, 0xff, 0xfe, 0x33, 0x44, 0x55]),
            domain: 0,
        },
        media_clock_offset: Some(0),
        source: None,
    }
}

/// "PTP": this machine's clock, run `DRIFT` fast from now.
fn drifting_clock() -> Arc<SharedStreamClock> {
    let clock = Arc::new(SharedStreamClock::new());
    let now = local_now_ns();
    clock.publish(Some(ClockModel {
        local_ref: now,
        ptp_ref: now,
        drift: DRIFT,
    }));
    clock
}

fn start(port: u16, on_sync_failure: OnSyncFailure) -> ReceiveSession {
    let info = stream(port);
    let mut options = ReceiveOptions::default();
    options.on_sync_failure = on_sync_failure;
    ReceiveSession::start_with(
        ReceiveTarget::one(Ipv4Addr::LOCALHOST, &info),
        ReceiveClock::Host(drifting_clock()),
        options,
        StreamDescription::of(&info),
    )
    .expect("the receiver starts")
}

/// Waits up to `limit` for an event `wanted` picks; every event seen.
fn wait_for(
    session: &ReceiveSession,
    cursor: &mut u64,
    limit: Duration,
    wanted: impl Fn(&ReceiveEvent) -> bool,
) -> (Option<ReceiveEvent>, Vec<ReceiveEvent>) {
    let until = Instant::now() + limit;
    let mut seen = Vec::new();
    while Instant::now() < until {
        for event in session.events(cursor) {
            seen.push(event.clone());
            if wanted(&event) {
                return (Some(event), seen);
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    (None, seen)
}

#[test]
#[ignore = "two minutes of real time: run with --ignored"]
fn a_drifting_sender_is_found_retimed_on_its_own_clock_and_brought_back_when_asked() {
    let (retimed_port, reported_port) = free_ports();
    let _senders = (Sender::start(retimed_port), Sender::start(reported_port));
    let began = Instant::now();
    let retimed = start(retimed_port, OnSyncFailure::Retime);
    let reported = start(reported_port, OnSyncFailure::Report);
    assert_eq!(retimed.timing_now(), Timing::Ptp);

    // Retimed, by default.
    let mut cursor = 0;
    let found = |e: &ReceiveEvent| matches!(e, ReceiveEvent::SyncFailure { .. });
    let (event, seen) = wait_for(&retimed, &mut cursor, Duration::from_secs(200), found);
    let after = began.elapsed();
    let Some(ReceiveEvent::SyncFailure { ppm, retimed: true }) = event else {
        panic!("no sync failure retimed after {after:?}: {seen:?}");
    };
    // The sender is slow against "PTP": its packets come later and later.
    assert!((ppm + DRIFT * 1e6).abs() < 5.0, "{ppm} ppm");
    assert!(after >= Duration::from_secs(118), "found after {after:?}");
    let Timing::Stream {
        why: Why::SyncFailure { ppm: said },
    } = retimed.timing_now()
    else {
        panic!("timed by {:?}", retimed.timing_now());
    };
    assert_eq!(said, ppm);
    // The clock that followed it beside PTP: settled already.
    assert!(retimed.settled());
    assert!(retimed.clock().clock().is_some());
    assert_eq!(retimed.sync_failures(), 1);

    // Only said, when so asked: still timed by PTP.
    let mut other = 0;
    let (event, seen) = wait_for(&reported, &mut other, Duration::from_secs(15), found);
    assert!(
        matches!(
            event,
            Some(ReceiveEvent::SyncFailure { retimed: false, .. })
        ),
        "{seen:?}"
    );
    assert_eq!(reported.timing_now(), Timing::Ptp);
    assert_eq!(reported.sync_failures(), 1);
    // Not retimed: nothing to bring back.
    assert!(!reported.return_to_ptp());

    // Nothing brings it back by itself; the operator does.
    std::thread::sleep(Duration::from_secs(2));
    assert!(!retimed
        .events(&mut cursor.clone())
        .iter()
        .any(|e| matches!(e, ReceiveEvent::RetimedByPtp { .. })));
    assert!(retimed.return_to_ptp(), "asked");
    let back = |e: &ReceiveEvent| matches!(e, ReceiveEvent::RetimedByPtp { .. });
    let (event, seen) = wait_for(&retimed, &mut cursor, Duration::from_secs(5), back);
    assert_eq!(
        event,
        Some(ReceiveEvent::RetimedByPtp { offset: 0 }),
        "{seen:?}"
    );
    assert_eq!(retimed.timing_now(), Timing::Ptp);
    // The count is kept.
    assert_eq!(retimed.sync_failures(), 1);
}
