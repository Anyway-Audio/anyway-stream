// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! What a packet of captured audio is stamped with, on the network: the
//! time it was captured, or, asked for, the time it is sent. On loopback.

use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyway_stream::capture::{self, CaptureSource, CaptureStamp, DEFAULT_CAPTURE_DELAY_MS};
use anyway_stream::clock::{ClockModel, MediaClock};
use anyway_stream::net;
use anyway_stream::proto::rtp::RtpPacket;
use anyway_stream::send_session::{SendConfig, SendSession};

/// The library has it with `test-hooks` only, and CI runs this test without.
#[allow(dead_code)]
#[path = "../src/judged.rs"]
mod judged;

const RATE: u32 = 48_000;

/// How far behind the media clock the timestamps of 200 packets are, in ms,
/// the least first.
struct Behind {
    /// When the packet arrives: the stamp, and how late the machine is. On a
    /// busy one all 200 may come late, so this is said and not judged.
    arrived: Vec<f64>,
    /// The same without the time by which the sender was woken late for that
    /// packet, as [`Sent::late_ns`](anyway_stream::send_session::Sent) says:
    /// what is left is the stamp, on a machine that wakes 15 ms late as well.
    due: Vec<f64>,
}

fn behind(stamp: CaptureStamp, group: Ipv4Addr) -> Option<Behind> {
    let interface = Ipv4Addr::LOCALHOST;
    let port = 5261;
    let socket = net::open_receiver(group, port, interface, true).ok()?;
    socket
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    // A card that captures now: a block each 10 ms.
    let (mut writer, reader) = capture::buffer(2, RATE, 65_536);
    let stop = Arc::new(AtomicBool::new(false));
    let stopping = stop.clone();
    let began = net::local_now_ns();
    let card = std::thread::spawn(move || {
        for block in 0i64.. {
            net::sleep_until(began + (block + 1) * 10_000_000);
            if stopping.load(Ordering::Relaxed) {
                return;
            }
            writer.write(&[0.25; 960], began + block * 10_000_000);
        }
    });
    let mut source = CaptureSource::new(reader, 2, RATE, &[0, 1], DEFAULT_CAPTURE_DELAY_MS)
        .unwrap()
        .stamped(stamp);
    let mut config = SendConfig::new("capture stamp", 2);
    config.destination = Some(group);
    config.port = port;
    let model = ClockModel::fixed(net::local_now_ns(), net::system_tai_ns());
    let mut session = match SendSession::open(interface, config, None, model) {
        Ok(session) => session,
        Err(error) => {
            eprintln!("skipped: no multicast on the loopback interface here: {error}");
            stop.store(true, Ordering::Relaxed);
            card.join().unwrap();
            return None;
        }
    };
    let media = MediaClock {
        sample_rate: RATE,
        offset: 0,
    };
    let mut all = Behind {
        arrived: Vec::new(),
        due: Vec::new(),
    };
    while all.due.len() < 200 {
        let sent = session.send_next(&mut source);
        if sent.resynced || sent.failed {
            continue;
        }
        let mut packet = [0u8; 2048];
        let length = match socket.recv(&mut packet) {
            Ok(length) => length,
            Err(error) => {
                eprintln!("skipped: multicast on loopback is not heard here: {error}");
                stop.store(true, Ordering::Relaxed);
                card.join().unwrap();
                return None;
            }
        };
        let now = media.timestamp_at(model.ptp_ns(net::local_now_ns()));
        let stamped = RtpPacket::parse(&packet[..length])
            .unwrap()
            .header
            .timestamp;
        let arrived = f64::from(now.wrapping_sub(stamped) as i32) / 48.0;
        all.arrived.push(arrived);
        all.due.push(arrived - sent.late_ns as f64 / 1e6);
    }
    stop.store(true, Ordering::Relaxed);
    card.join().unwrap();
    all.arrived.sort_by(f64::total_cmp);
    all.due.sort_by(f64::total_cmp);
    Some(all)
}

/// [`behind`], and the longest wait of a thread for a processor meanwhile.
fn watched(stamp: CaptureStamp, group: Ipv4Addr) -> Option<(Behind, Duration)> {
    let (all, wait) = judged::longest_wait(|| behind(stamp, group));
    Some((all?, wait))
}

/// Each packet is stamped `ms` before it is due: the least and the median of
/// the 200 are that, and at most a millisecond more, the way to the receiver.
/// If not, says what is needed to tell a wrong stamp from a machine that was
/// busy.
fn assert_stamped(what: &str, (all, wait): &(Behind, Duration), ms: f64) {
    // The clock is read in whole frames, so up to one (0.02 ms) less.
    let range = ms - 0.05..=ms + 1.0;
    let (least, median) = (all.due[0], all.due[all.due.len() / 2]);
    let said = format!(
        "{what}: {least:.2} ms behind the media clock when due, the median {median:.2}; \
         {:.2} on arrival, the median {:.2}, the latest {:.2}; \
         a thread waited {wait:?} for a processor at most",
        all.arrived[0],
        all.arrived[all.arrived.len() / 2],
        all.arrived[all.arrived.len() - 1],
    );
    eprintln!("{said}");
    assert!(
        range.contains(&least) && range.contains(&median),
        "not {range:?}: {said}"
    );
}

#[test]
fn a_captured_packet_is_stamped_with_its_capture_or_when_it_is_sent() {
    let Some(captured) = watched(CaptureStamp::Captured, Ipv4Addr::new(239, 69, 250, 201)) else {
        return;
    };
    let sent = watched(CaptureStamp::Sent, Ipv4Addr::new(239, 69, 250, 202)).unwrap();
    // A packet is due when its last frame is: its own millisecond after its
    // first, and the capture delay after that where that is the stamp.
    assert_stamped("captured", &captured, DEFAULT_CAPTURE_DELAY_MS + 1.0);
    assert_stamped("sent", &sent, 1.0);
}
