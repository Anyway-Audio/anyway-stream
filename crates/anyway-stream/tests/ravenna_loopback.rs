// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! `RavennaBrowser` on `anyway_dns`'s driver, end to end on loopback:
//! a session registered with a `anyway_dns` responder and served over
//! RTSP is added, with its description, and removed by its goodbye.
//!
//! Built only with the `test-hooks` feature, ignored by default, and does
//! nothing unless `ANYWAY_STREAM_MDNS_TESTS=1` (then it fails, never skips):
//!
//! `ANYWAY_STREAM_MDNS_TESTS=1 cargo test -p anyway-stream --features test-hooks --test ravenna_loopback -- --ignored --nocapture`
//!
//! Never on a real network: both drivers are started for tests, on the
//! loopback interface only, on 239.255.83.40 and port 47340 instead of
//! multicast DNS's own, with a multicast time to live of 0.

#[path = "../src/env_alias.rs"]
mod env_alias;

use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpListener};
use std::time::{Duration, Instant};

use anyway_dns::driver::{Mdns, MdnsConfig, TestNetwork};
use anyway_dns::responder::ServiceSpec;
use anyway_dns::sd::ServiceType;
use anyway_dns::{Name, Txt};
use anyway_stream::ravenna::{RavennaBrowser, RavennaEvent};

const NETWORK: TestNetwork = TestNetwork {
    group: Ipv4Addr::new(239, 255, 83, 40),
    port: 47340,
};

const SDP: &str = "v=0\r\no=- 77 1 IN IP4 127.0.0.1\r\ns=Stage Left\r\n\
                   c=IN IP4 239.69.0.5/32\r\nt=0 0\r\nm=audio 5004 RTP/AVP 97\r\n\
                   a=rtpmap:97 L24/48000/2\r\na=ptime:1\r\n";

/// An RTSP server on loopback that answers every DESCRIBE with [`SDP`].
fn rtsp_server() -> u16 {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut request = Vec::new();
            let mut byte = [0u8; 1];
            while !request.ends_with(b"\r\n\r\n") {
                if stream.read_exact(&mut byte).is_err() {
                    break;
                }
                request.push(byte[0]);
            }
            let answer = format!(
                "RTSP/1.0 200 OK\r\nCSeq: 1\r\nContent-Type: application/sdp\r\n\
                 Content-Length: {}\r\n\r\n{SDP}",
                SDP.len()
            );
            let _ = stream.write_all(answer.as_bytes());
        }
    });
    port
}

fn next(browser: &RavennaBrowser, limit: Duration) -> Option<(RavennaEvent, Duration)> {
    let start = Instant::now();
    while start.elapsed() < limit {
        if let Some(event) = browser.next_event() {
            return Some((event, start.elapsed()));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    None
}

#[test]
#[ignore]
fn a_registered_session_is_added_then_removed() {
    if !env_alias::var("ANYWAY_STREAM_MDNS_TESTS").is_ok_and(|v| v == "1") {
        eprintln!("skipped: set ANYWAY_STREAM_MDNS_TESTS=1 to run");
        return;
    }
    let port = rtsp_server();
    let browser = RavennaBrowser::start_for_test(NETWORK).unwrap();

    let mut config = MdnsConfig::default();
    config.host = Some(Name::new("device-test.local").unwrap());
    config.seed = Some(40);
    let device = Mdns::start_for_test(config, NETWORK).unwrap();
    let kind = ServiceType::new("_rtsp._tcp", "local")
        .unwrap()
        .with_subtype("_ravenna_session")
        .unwrap();
    let mut spec = ServiceSpec::new("Stage Left", kind, port);
    spec.txt = Txt::new([&b"txtvers=1"[..]]).unwrap();
    let registration = device.register(spec).unwrap();

    let (event, after) = next(&browser, Duration::from_secs(10)).expect("added");
    println!("added after {} ms", after.as_millis());
    let RavennaEvent::Added(session) = event else {
        panic!("not added: {event:?}");
    };
    assert_eq!(session.name, "Stage Left");
    assert_eq!(session.address, Ipv4Addr::LOCALHOST);
    assert_eq!(session.port, port);
    assert_eq!(session.sdp, SDP);
    assert_eq!(session.streams.len(), 1);

    registration.unregister();
    let (event, after) = next(&browser, Duration::from_secs(5)).expect("removed");
    println!("removed {} ms after the goodbye", after.as_millis());
    match event {
        RavennaEvent::Removed { name, address } => {
            assert_eq!(name, "Stage Left");
            assert_eq!(address, Ipv4Addr::LOCALHOST);
        }
        other => panic!("not removed: {other:?}"),
    }
    let start = Instant::now();
    drop(browser);
    drop(device);
    println!("stopped in {} ms", start.elapsed().as_millis());
}

/// Anyway Stream's own listing and describe server, found and read by its
/// own RAVENNA browser: the whole of RAVENNA discovery, both ends ours.
#[test]
#[ignore]
fn our_own_listing_is_found_and_described() {
    use anyway_stream::describe_server::{self, Catalogue, DescribeServer, ServerConfig};
    use std::net::SocketAddrV4;

    if !env_alias::var("ANYWAY_STREAM_MDNS_TESTS").is_ok_and(|v| v == "1") {
        eprintln!("skipped: set ANYWAY_STREAM_MDNS_TESTS=1 to run");
        return;
    }
    let sdp = SDP
        .replace("o=- 77 ", "o=- 78 ")
        .replace("Stage Left", "Desk Mix");
    let catalogue = Catalogue::new(4);
    let described = catalogue.add(78, "Desk Mix", &sdp).unwrap();
    let server = DescribeServer::start(
        catalogue,
        ServerConfig::new(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)),
    )
    .unwrap();
    let port = server.local_addr().port();

    // Its own group and port: started after the other test's, if both run.
    let network = TestNetwork {
        group: Ipv4Addr::new(239, 255, 83, 41),
        port: 47341,
    };
    let browser = RavennaBrowser::start_for_test(network).unwrap();
    let mut config = MdnsConfig::default();
    config.host = Some(Name::new("anyway-send-test.local").unwrap());
    config.seed = Some(41);
    let device = Mdns::start_for_test(config, network).unwrap();
    let advertised = describe_server::advertise(&device, &described, port).unwrap();

    let (event, after) = next(&browser, Duration::from_secs(10)).expect("added");
    println!("added after {} ms", after.as_millis());
    let RavennaEvent::Added(session) = event else {
        panic!("not added: {event:?}");
    };
    assert_eq!(session.name, "Desk Mix");
    assert_eq!(session.port, port);
    assert_eq!(session.sdp, sdp);
    assert!(advertised.poll().is_none());
    assert!(server.stats().served >= 1);

    drop(advertised);
    let (event, _) = next(&browser, Duration::from_secs(5)).expect("removed");
    assert!(
        matches!(event, RavennaEvent::Removed { ref name, .. } if name == "Desk Mix"),
        "{event:?}"
    );
}
