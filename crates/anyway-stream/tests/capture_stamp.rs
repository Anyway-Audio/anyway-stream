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

const RATE: u32 = 48_000;

/// How far behind the media clock a packet's timestamp is when the packet
/// arrives, in ms: the tenth least of 200. A busy machine wakes a thread
/// late, never early, so those that came least late say what the stamp is;
/// the median moves with the machine's load.
fn behind(stamp: CaptureStamp, group: Ipv4Addr) -> Option<f64> {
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
    let mut all = Vec::new();
    while all.len() < 200 {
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
        all.push(f64::from(now.wrapping_sub(stamped) as i32) / 48.0);
    }
    stop.store(true, Ordering::Relaxed);
    card.join().unwrap();
    all.sort_by(f64::total_cmp);
    Some(all[all.len() / 20])
}

#[test]
fn a_captured_packet_is_stamped_with_its_capture_or_when_it_is_sent() {
    let Some(captured) = behind(CaptureStamp::Captured, Ipv4Addr::new(239, 69, 250, 201)) else {
        return;
    };
    let sent = behind(CaptureStamp::Sent, Ipv4Addr::new(239, 69, 250, 202)).unwrap();
    eprintln!("behind the media clock on arrival: captured {captured:.2} ms, sent {sent:.2} ms");
    assert!((25.0..=27.0).contains(&captured), "{captured} ms");
    assert!((1.0..=2.0).contains(&sent), "{sent} ms");
}
