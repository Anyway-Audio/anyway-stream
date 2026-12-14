// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! `RavennaBrowser` on `paradiso_dns`'s driver, end to end on loopback:
//! a session registered with a `paradiso_dns` responder and served over
//! RTSP is added, with its description, and removed by its goodbye.
//!
//! Built only with the `test-hooks` feature, ignored by default, and does
//! nothing unless `PARADISO_MDNS_TESTS=1` (then it fails, never skips):
//!
//! `PARADISO_MDNS_TESTS=1 cargo test -p paradiso --features test-hooks --test ravenna_loopback -- --ignored --nocapture`
//!
//! Never on a real network: both drivers are started for tests, on the
//! loopback interface only, on 239.255.83.40 and port 47340 instead of
//! multicast DNS's own, with a multicast time to live of 0.

use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpListener};
use std::time::{Duration, Instant};

use paradiso::ravenna::{RavennaBrowser, RavennaEvent};
use paradiso_dns::driver::{Mdns, MdnsConfig, TestNetwork};
use paradiso_dns::responder::ServiceSpec;
use paradiso_dns::sd::ServiceType;
use paradiso_dns::{Name, Txt};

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
    if !std::env::var("PARADISO_MDNS_TESTS").is_ok_and(|v| v == "1") {
        eprintln!("skipped: set PARADISO_MDNS_TESTS=1 to run");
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
