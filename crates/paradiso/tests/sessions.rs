//! The sessions that receive and send a stream, on a real interface.

use std::net::Ipv4Addr;
use std::time::Instant;

use paradiso::net;
use paradiso::proto::pcm::Encoding;
use paradiso::proto::sdp::{RefClock, StreamInfo};
use paradiso::receive_session::{ReceiveOptions, ReceiveSession, Timing};

/// The first interface with an address, or none on a machine without one.
fn interface() -> Option<Ipv4Addr> {
    let found = net::interfaces()
        .into_iter()
        .next()
        .map(|(_, address)| address);
    if found.is_none() {
        eprintln!("no network interface: skipped");
    }
    found
}

fn stream(origin: Ipv4Addr, destination: Ipv4Addr) -> StreamInfo {
    StreamInfo {
        name: "session test".to_string(),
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

#[test]
fn a_session_stops_when_dropped() {
    let Some(interface) = interface() else { return };
    let stream = stream(interface, Ipv4Addr::new(239, 69, 250, 1));
    let session = ReceiveSession::start(
        interface,
        &stream,
        None,
        ReceiveOptions {
            stream_clock: false,
            hold_delay: false,
            read_behind_frames: None,
        },
    )
    .expect("the session starts");
    assert!(
        matches!(session.timing(), Timing::Stream { why } if why == "the stream names no PTP clock")
    );
    assert!(session.stream_timed());
    assert!(!session.settled());
    assert_eq!(session.stats().packets, 0);
    // A recording reads a stream timed from its packets 250 ms behind.
    assert_eq!(session.read_behind_frames(), 12_000);

    // A sound card's callback may outlive the session it reads from.
    let mut reader = session.reader();
    let dropping = Instant::now();
    drop(session);
    assert!(dropping.elapsed().as_secs_f64() < 1.0);
    let mut audio = [1.0f32; 96];
    reader.read(0, &mut audio);
    assert!(audio.iter().all(|sample| *sample == 0.0));
}
