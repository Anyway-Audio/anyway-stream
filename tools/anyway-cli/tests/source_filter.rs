// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! `anyway receive NAME` takes packets only from the address the stream's
//! announcement names in its source filter, and says so when another host
//! sends to the group. On loopback; Linux, which has all of 127.0.0.0/8.

#![cfg(target_os = "linux")]

use std::net::{Ipv4Addr, SocketAddrV4};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyway_stream::net;
use anyway_stream::proto::pcm::Encoding;
use anyway_stream::proto::sap;
use anyway_stream::sender::Packetizer;

const NAMED: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 1);
const OTHER: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 2);

/// `receive`'s output for a stream announced as sent by [`NAMED`], whose
/// packets come from `from`.
fn received(name: &str, group: Ipv4Addr, from: Ipv4Addr) -> (String, String) {
    let sdp = format!(
        "v=0\r\no=- 7 1 IN IP4 {NAMED}\r\ns={name}\r\nc=IN IP4 {group}/1\r\nt=0 0\r\n\
         m=audio 5004 RTP/AVP 97\r\na=rtpmap:97 L24/48000/2\r\na=ptime:1\r\n\
         a=source-filter: incl IN IP4 {group} {NAMED}\r\n"
    );
    let announcement = sap::write(false, sap::id_hash(&sdp), NAMED, &sdp);
    let stop = Arc::new(AtomicBool::new(false));
    let sending = std::thread::spawn({
        let stop = stop.clone();
        move || {
            let announcer = net::open_sender(NAMED, 1, 0).unwrap();
            let sender = net::open_sender(from, 1, 0).unwrap();
            let mut packets = Packetizer::new(97, Encoding::L24, 2, 5, 0);
            let mut packet = Vec::new();
            let began = Instant::now();
            for n in 0u32.. {
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                if n % 500 == 0 {
                    let to = SocketAddrV4::new(sap::MULTICAST, sap::PORT);
                    announcer.send_to(&announcement, to).unwrap();
                }
                packets.packet(n * 48, &[0.25; 96], &mut packet);
                let _ = sender.send_to(&packet, SocketAddrV4::new(group, 5004));
                let due = Duration::from_millis(u64::from(n) + 1);
                std::thread::sleep(due.saturating_sub(began.elapsed()));
            }
        }
    });
    let output = Command::new(env!("CARGO_BIN_EXE_anyway"))
        .args([
            "--interface",
            "127.0.0.1",
            "receive",
            name,
            "--seconds",
            "7",
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    stop.store(true, Ordering::Relaxed);
    sending.join().unwrap();
    let text = |bytes| String::from_utf8_lossy(bytes).into_owned();
    (text(&output.stdout), text(&output.stderr))
}

#[test]
fn a_stream_found_by_name_is_taken_from_the_address_it_names_only() {
    let (out, err) = received("Filter right", Ipv4Addr::new(239, 69, 217, 1), NAMED);
    assert!(!out.contains("| 0 pkt/s"), "{out}\n{err}");
    assert!(out.contains(" pkt/s"), "{out}\n{err}");
    assert!(!err.contains("not played"), "{err}");

    let (out, err) = received("Filter wrong", Ipv4Addr::new(239, 69, 217, 2), OTHER);
    let lines: Vec<&str> = out.lines().filter(|l| l.contains(" pkt/s")).collect();
    assert!(lines.len() >= 5, "{out}\n{err}");
    assert!(
        lines.iter().all(|l| l.contains("| 0 pkt/s")),
        "{out}\n{err}"
    );
    let said = "Packets come to 239.69.217.2:5004 from 127.0.0.2, but the stream's \
                description names 127.0.0.1 as its sender: they are not played.";
    assert_eq!(err.matches(said).count(), 1, "{err}");
    assert!(!err.contains("No packets"), "{err}");
}
