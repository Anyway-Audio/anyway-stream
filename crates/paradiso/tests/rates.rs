// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Sample rates, encodings, packet times and packet sizes other than
//! 48 kHz L24 1 ms, through real sockets on the loopback interface (or the
//! one `PARADISO_TEST_INTERFACE` names): what a sender sends is received
//! bit for bit, and what is refused is refused with a reason.

use std::net::Ipv4Addr;
use std::time::{Duration, Instant};

use paradiso::clock::{ClockModel, MediaClock};
use paradiso::net;
use paradiso::proto::pcm::Encoding;
use paradiso::proto::sdp::{RefClock, StreamInfo};
use paradiso::receive_session::{ReceiveOptions, ReceiveSession};

/// As in `tests/sessions.rs`: the loopback interface if multicast works on
/// it, the one `PARADISO_TEST_INTERFACE` names, or none (skipped).
fn interface() -> Option<Ipv4Addr> {
    static CHOSEN: std::sync::OnceLock<Option<Ipv4Addr>> = std::sync::OnceLock::new();
    let chosen = *CHOSEN.get_or_init(|| {
        match std::env::var("PARADISO_TEST_INTERFACE") {
            Ok(text) => match text.parse::<Ipv4Addr>() {
                Ok(address) => return Some(address),
                Err(_) => panic!("PARADISO_TEST_INTERFACE must be an IPv4 address, not {text:?}"),
            },
            Err(std::env::VarError::NotPresent) => {}
            Err(error) => panic!("PARADISO_TEST_INTERFACE: {error}"),
        }
        multicast_works_on(Ipv4Addr::LOCALHOST).then_some(Ipv4Addr::LOCALHOST)
    });
    if chosen.is_none() {
        eprintln!("skipped: set PARADISO_TEST_INTERFACE");
    }
    chosen
}

fn multicast_works_on(interface: Ipv4Addr) -> bool {
    let group = Ipv4Addr::new(239, 69, 240, 250);
    let Ok(listener) = net::open_receiver(group, 0, interface, true) else {
        return false;
    };
    let Ok(port) = listener.local_addr().map(|address| address.port()) else {
        return false;
    };
    let Ok(sender) = net::open_sender(interface, 1, 0) else {
        return false;
    };
    let until = Instant::now() + Duration::from_secs(1);
    let mut buf = [0u8; 16];
    while Instant::now() < until {
        if sender.send_to(b"probe", (group, port)).is_err() {
            return false;
        }
        if listener.recv(&mut buf).is_ok_and(|length| length == 5) {
            return true;
        }
    }
    false
}

fn stream(origin: Ipv4Addr, destination: Ipv4Addr) -> StreamInfo {
    StreamInfo {
        name: "rates test".to_string(),
        origin,
        session_id: 1,
        session_version: 1,
        destination,
        port: 5004,
        ttl: 32,
        payload_type: 97,
        encoding: Encoding::L24,
        sample_rate: 48_000,
        channels: 2,
        frames_per_packet: 48,
        ref_clock: RefClock::Local,
        media_clock_offset: Some(0),
        source: None,
    }
}

fn stream_timed() -> ReceiveOptions {
    ReceiveOptions {
        stream_clock: true,
        ..ReceiveOptions::default()
    }
}

#[allow(dead_code)]
fn free_running() -> ClockModel {
    ClockModel::fixed(net::local_now_ns(), net::system_tai_ns())
}

#[allow(dead_code)]
fn media(rate: u32) -> MediaClock {
    MediaClock {
        sample_rate: rate,
        offset: 0,
    }
}

/// A datagram longer than the receive buffer used to be cut to it (2,048
/// bytes) and, when what was left was whole frames, taken as a shorter
/// packet: the audio after the cut lost and the next packet's frames
/// misplaced. A datagram up to ST 2110-10's extended size (8,960 bytes,
/// clause 6.4) is now taken whole, and a longer one is refused, not cut.
#[test]
fn a_long_datagram_is_taken_whole_or_refused_never_cut() {
    let Some(interface) = interface() else { return };
    let group = Ipv4Addr::new(239, 69, 241, 1);
    let mut info = stream(interface, group);
    info.encoding = Encoding::L16;
    let receiver =
        ReceiveSession::start(interface, &info, None, stream_timed()).expect("the receiver starts");
    let socket = net::open_sender(interface, 1, 0).expect("a sender socket");
    let send = |sequence: u16, timestamp: u32, frames: usize| {
        let mut packet = vec![0u8; 12 + frames * 4];
        paradiso::proto::rtp::RtpHeader {
            marker: false,
            payload_type: 97,
            sequence,
            timestamp,
            ssrc: 0x1234_5678,
        }
        .write(&mut packet);
        for (i, sample) in packet[12..].as_chunks_mut::<2>().0.iter_mut().enumerate() {
            *sample = ((i % 30_000) as i16 + 1).to_be_bytes();
        }
        socket.send_to(&packet, (group, info.port)).expect("sent");
    };
    // 997 frames of L16 stereo: a 4,000-byte datagram.
    send(1, 10_000, 997);
    std::thread::sleep(Duration::from_millis(100));
    let mut reader = receiver.reader();
    assert_eq!(reader.head(), Some(10_000 + 997), "taken whole");
    let mut audio = vec![0f32; 2];
    reader.read(10_000 + 996, &mut audio);
    assert_eq!(audio[1], (996 * 2 + 1 + 1) as f32 / 32_768.0);
    // Past the extended size: refused, not cut and taken.
    send(2, 10_997, 2_300);
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(reader.head(), Some(10_000 + 997), "not taken");
    assert_eq!(receiver.stats().rejected, 1);
}
