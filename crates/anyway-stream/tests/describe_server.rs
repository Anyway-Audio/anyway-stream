// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The describe server on loopback: descriptions over HTTP and RTSP, read
//! by plain sockets and by Anyway Stream's own RAVENNA client, and its
//! limits. Loopback only: nothing here listens on any other address.

use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddrV4, TcpStream};
use std::time::{Duration, Instant};

use anyway_stream::describe_server::{Catalogue, DescribeServer, ServerConfig, ServerLimits};
use anyway_stream::ravenna;

const SDP: &str = "v=0\r\no=- 4242 1 IN IP4 127.0.0.1\r\ns=Stage Left\r\n\
                   c=IN IP4 239.69.0.5/32\r\nt=0 0\r\nm=audio 5004 RTP/AVP 97\r\n\
                   a=rtpmap:97 L24/48000/2\r\na=ptime:1\r\n";

fn config() -> ServerConfig {
    ServerConfig::new(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
}

fn exchange(port: u16, request: &str) -> String {
    let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream.write_all(request.as_bytes()).unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).unwrap();
    answer
}

#[test]
fn serves_a_description_over_http_and_rtsp() {
    let catalogue = Catalogue::new(8);
    let _entry = catalogue.add(4242, "Stage Left", SDP).unwrap();
    let server = DescribeServer::start(catalogue.clone(), config()).unwrap();
    let port = server.local_addr().port();
    assert_eq!(*server.local_addr().ip(), Ipv4Addr::LOCALHOST);

    let answer = exchange(
        port,
        "GET /sdp/4242.sdp HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
    );
    assert!(answer.starts_with("HTTP/1.1 200 OK\r\n"), "{answer}");
    assert!(answer.contains("Content-Type: application/sdp\r\n"));
    assert!(answer.contains("Cache-Control: no-cache\r\n"));
    assert!(answer.ends_with(SDP));

    let answer = exchange(
        port,
        "GET /by-name/Stage%20Left HTTP/1.1\r\nHost: localhost\r\n\r\n",
    );
    assert!(answer.ends_with(SDP), "{answer}");

    // What Anyway Stream's own RAVENNA client asks.
    let fetched = ravenna::describe(
        Ipv4Addr::LOCALHOST,
        port,
        "Stage Left",
        Duration::from_secs(5),
    )
    .unwrap();
    assert_eq!(fetched, SDP);

    let stats = server.stats();
    assert_eq!(stats.answered, 3);
    assert_eq!(stats.refused_peers, 0);
}

#[test]
fn rtsp_keeps_the_connection_for_the_next_request() {
    let catalogue = Catalogue::new(8);
    let _entry = catalogue.add(4242, "Stage Left", SDP).unwrap();
    let server = DescribeServer::start(catalogue, config()).unwrap();
    let mut stream = TcpStream::connect(server.local_addr()).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream
        .write_all(
            b"OPTIONS * RTSP/1.0\r\nCSeq: 1\r\n\r\n\
              DESCRIBE rtsp://127.0.0.1/by-name/Stage%20Left RTSP/1.0\r\nCSeq: 2\r\n\r\n",
        )
        .unwrap();
    let mut got = Vec::new();
    let mut chunk = [0u8; 1024];
    while !String::from_utf8_lossy(&got).ends_with(SDP) {
        let n = stream.read(&mut chunk).unwrap();
        assert!(n > 0, "closed early: {}", String::from_utf8_lossy(&got));
        got.extend_from_slice(&chunk[..n]);
    }
    let got = String::from_utf8(got).unwrap();
    assert!(got.starts_with("RTSP/1.0 200 OK\r\nCSeq: 1\r\nPublic: OPTIONS, DESCRIBE\r\n"));
    assert!(got.contains("RTSP/1.0 200 OK\r\nCSeq: 2\r\n"));
}

#[test]
fn a_new_version_is_served_and_a_dropped_entry_is_not() {
    let catalogue = Catalogue::new(8);
    let mut entry = catalogue.add(4242, "Stage Left", SDP).unwrap();
    let server = DescribeServer::start(catalogue.clone(), config()).unwrap();
    let port = server.local_addr().port();

    let newer = SDP.replace("4242 1 IN", "4242 2 IN");
    entry.offer(&newer);
    assert!(!entry.owed());
    let answer = exchange(port, "GET /sdp/4242.sdp HTTP/1.0\r\n\r\n");
    assert!(answer.ends_with(&newer), "{answer}");

    drop(entry);
    assert_eq!(catalogue.len(), 0);
    let answer = exchange(port, "GET /sdp/4242.sdp HTTP/1.0\r\n\r\n");
    assert!(answer.starts_with("HTTP/1.1 404 Not Found\r\n"), "{answer}");
}

#[test]
fn a_slow_client_is_cut_off_at_the_deadline() {
    let catalogue = Catalogue::new(8);
    let mut limits = ServerLimits::default();
    limits.connection_time = Duration::from_millis(300);
    let mut config = config();
    config.limits = limits;
    let server = DescribeServer::start(catalogue, config).unwrap();
    let mut stream = TcpStream::connect(server.local_addr()).unwrap();
    stream.write_all(b"GET /sdp/1.sdp HTT").unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let start = Instant::now();
    let mut rest = Vec::new();
    let _ = stream.read_to_end(&mut rest);
    let took = start.elapsed();
    assert!(rest.is_empty(), "{}", String::from_utf8_lossy(&rest));
    assert!(took < Duration::from_secs(3), "{took:?}");
    let deadline = Instant::now() + Duration::from_secs(2);
    while server.stats().timed_out == 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(server.stats().timed_out, 1);
}

#[test]
fn connections_beyond_the_cap_are_closed_at_once() {
    let catalogue = Catalogue::new(8);
    let _entry = catalogue.add(4242, "Stage Left", SDP).unwrap();
    let mut config = config();
    config.limits.max_connections = 2;
    config.limits.connection_time = Duration::from_secs(5);
    let server = DescribeServer::start(catalogue, config).unwrap();
    let address = server.local_addr();
    // Two idle connections take both places.
    let _a = TcpStream::connect(address).unwrap();
    let _b = TcpStream::connect(address).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while server.stats().open < 2 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(server.stats().open, 2);

    let mut third = TcpStream::connect(address).unwrap();
    third
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let _ = third.write_all(b"GET /sdp/4242.sdp HTTP/1.0\r\n\r\n");
    let mut got = Vec::new();
    let _ = third.read_to_end(&mut got);
    assert!(got.is_empty(), "{}", String::from_utf8_lossy(&got));
    assert_eq!(server.stats().refused_busy, 1);

    // A place freed is taken again.
    drop(_a);
    let deadline = Instant::now() + Duration::from_secs(2);
    while server.stats().open > 1 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    let answer = exchange(address.port(), "GET /sdp/4242.sdp HTTP/1.0\r\n\r\n");
    assert!(answer.ends_with(SDP), "{answer}");
}

#[test]
fn an_oversized_head_is_answered_431_and_closed() {
    let catalogue = Catalogue::new(8);
    let server = DescribeServer::start(catalogue, config()).unwrap();
    let mut stream = TcpStream::connect(server.local_addr()).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut long = b"GET /".to_vec();
    long.resize(64 * 1024, b'a');
    let _ = stream.write_all(&long);
    let mut got = Vec::new();
    let _ = stream.read_to_end(&mut got);
    let got = String::from_utf8_lossy(&got);
    // The rest is read and dropped before the close, so the answer arrives
    // rather than a reset.
    assert!(got.starts_with("HTTP/1.1 431 "), "{got}");
    let deadline = Instant::now() + Duration::from_secs(2);
    while server.stats().bad_requests == 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(server.stats().bad_requests, 1);
}

#[test]
fn stops_when_dropped() {
    let catalogue = Catalogue::new(8);
    let server = DescribeServer::start(catalogue, config()).unwrap();
    let address = server.local_addr();
    let start = Instant::now();
    drop(server);
    assert!(start.elapsed() < Duration::from_secs(2));
    assert!(TcpStream::connect_timeout(&address.into(), Duration::from_millis(500)).is_err());
}

#[test]
fn one_peer_cannot_take_every_place() {
    let catalogue = Catalogue::new(8);
    let _entry = catalogue.add(4242, "Stage Left", SDP).unwrap();
    let mut config = config();
    config.limits.max_connections = 8;
    config.limits.max_per_peer = 1;
    config.limits.connection_time = Duration::from_secs(5);
    let server = DescribeServer::start(catalogue, config).unwrap();
    let address = server.local_addr();
    let _idle = TcpStream::connect(address).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while server.stats().open < 1 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    // The same address again: dropped, though seven places are free.
    let mut second = TcpStream::connect(address).unwrap();
    second
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut got = Vec::new();
    let _ = second.read_to_end(&mut got);
    assert!(got.is_empty());
    assert_eq!(server.stats().refused_busy, 1);
}

#[test]
fn host_refusals_are_counted() {
    let catalogue = Catalogue::new(8);
    let _entry = catalogue.add(4242, "Stage Left", SDP).unwrap();
    let server = DescribeServer::start(catalogue, config()).unwrap();
    let answer = exchange(
        server.local_addr().port(),
        "GET /sdp/4242.sdp HTTP/1.1\r\nHost: rebound.example\r\n\r\n",
    );
    assert!(answer.starts_with("HTTP/1.1 403 Forbidden\r\n"), "{answer}");
    let stats = server.stats();
    assert_eq!(
        (stats.refused_hosts, stats.answered, stats.served),
        (1, 0, 0)
    );
}
