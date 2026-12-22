// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The analyzer on a capture tcpdump makes of real datagrams: a paced
//! RTP stream and PTP messages (domain 110) sent over the loopback
//! interface. To be run where capturing on `lo` is allowed and reaches
//! no network: a network namespace of its own, or CI's container:
//!
//! ```text
//! cargo test -p anyway-analyzer --test loopback_capture --no-run
//! unshare -rn sh -c 'ip link set lo up && ANYWAY_ANALYZER_CAPTURE_TESTS=1 \
//!     cargo test -p anyway-analyzer --test loopback_capture -- --ignored --nocapture'
//! ```
//!
//! Without `ANYWAY_ANALYZER_CAPTURE_TESTS` the test does nothing.

#![cfg(target_os = "linux")]

use std::fs::File;
use std::io::BufReader;
use std::net::{Ipv4Addr, UdpSocket};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyway_analyzer::{read_capture, Analyzer, Options, RateFrom, ReferenceKind};
use anyway_stream_proto::ptp::{
    self, Announce, ClockIdentity, Header, Message, PortIdentity, FLAG_TWO_STEP,
};
use anyway_stream_proto::rtp::RtpHeader;

const DOMAIN: u8 = 110;
const PACKETS: u32 = 2000;

fn now_ns() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("a clock after 1970")
        .as_nanos() as i64
}

#[test]
#[ignore = "captures on the loopback interface: see the file's head"]
fn a_stream_and_ptp_sent_over_loopback_are_measured_from_tcpdumps_capture() {
    if std::env::var_os("ANYWAY_ANALYZER_CAPTURE_TESTS").is_none() {
        eprintln!("ANYWAY_ANALYZER_CAPTURE_TESTS is not set: nothing captured");
        return;
    }
    let path = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("loopback.pcap");
    let _ = std::fs::remove_file(&path);
    let mut tcpdump = Command::new("tcpdump")
        .args([
            "-i",
            "lo",
            "-U",
            "--immediate-mode",
            "-Z",
            "root",
            "--time-stamp-precision=nano",
            "-w",
        ])
        .arg(&path)
        .arg("udp")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("tcpdump is installed");
    // The file's header is written once tcpdump listens.
    let began = Instant::now();
    while std::fs::metadata(&path).map_or(0, |m| m.len()) < 24 {
        assert!(
            began.elapsed() < Duration::from_secs(10),
            "tcpdump did not start"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(Duration::from_millis(200));

    // Something to receive the stream, so that no ICMP comes back.
    let _listener = UdpSocket::bind((Ipv4Addr::LOCALHOST, 5004)).expect("port 5004 on loopback");
    let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("a socket on loopback");
    let leader = PortIdentity {
        clock: ClockIdentity([0x02, 0, 0, 0xff, 0xfe, 0, 0, 1]),
        port: 1,
    };
    let header = |flags: u16, sequence_id: u16, log_interval: i8| Header {
        message_type: 0,
        domain: DOMAIN,
        flags,
        correction: 0,
        source: leader,
        sequence_id,
        log_interval,
    };
    let start = Instant::now();
    let start_ns = now_ns();
    let mut packet = vec![0u8; 12 + 288];
    for n in 0..PACKETS {
        let due = Duration::from_millis(u64::from(n));
        if let Some(wait) = due.checked_sub(start.elapsed()) {
            std::thread::sleep(wait);
        }
        // PTP time taken as the system clock's: what a test can have.
        let sampled_ns = start_ns + i64::from(n) * 1_000_000;
        RtpHeader {
            marker: false,
            payload_type: 97,
            sequence: n as u16,
            timestamp: ((i128::from(sampled_ns) * 48_000 / 1_000_000_000) & 0xffff_ffff) as u32,
            ssrc: 0xa11c_e000,
        }
        .write(&mut packet);
        socket
            .send_to(&packet, (Ipv4Addr::LOCALHOST, 5004))
            .expect("a send on loopback");
        if n % 125 == 0 {
            let sequence_id = (n / 125) as u16;
            let sync = ptp::write(
                &header(FLAG_TWO_STEP, sequence_id, -3),
                &Message::Sync { origin_ns: 0 },
            );
            let sent_ns = now_ns();
            let _ = socket.send_to(
                &sync.expect("a body"),
                (Ipv4Addr::LOCALHOST, ptp::EVENT_PORT),
            );
            let follow_up = ptp::write(
                &header(0, sequence_id, -3),
                &Message::FollowUp {
                    precise_origin_ns: sent_ns,
                },
            );
            let _ = socket.send_to(
                &follow_up.expect("a body"),
                (Ipv4Addr::LOCALHOST, ptp::GENERAL_PORT),
            );
        }
        if n % 1000 == 0 {
            let announce = Message::Announce(Announce {
                origin_ns: 0,
                utc_offset: 37,
                priority1: 250,
                clock_class: 248,
                clock_accuracy: 0xfe,
                variance: 0xffff,
                priority2: 250,
                grandmaster: leader.clock,
                steps_removed: 0,
                time_source: 0xa0,
            });
            let bytes = ptp::write(&header(0, (n / 1000) as u16, 0), &announce).expect("a body");
            let _ = socket.send_to(&bytes, (Ipv4Addr::LOCALHOST, ptp::GENERAL_PORT));
        }
    }
    std::thread::sleep(Duration::from_millis(300));
    let stopped = Command::new("kill")
        .args(["-INT", &tcpdump.id().to_string()])
        .status()
        .expect("kill");
    assert!(stopped.success());
    tcpdump.wait().expect("tcpdump ends");

    let mut analyzer = Analyzer::new(Options::default());
    read_capture(
        &mut analyzer,
        BufReader::new(File::open(&path).expect("the capture")),
    )
    .expect("tcpdump's file reads");
    let report = analyzer.report();
    println!("{report}");

    assert_eq!(report.streams.len(), 1, "{report}");
    let s = &report.streams[0];
    let m = &s.measures;
    assert_eq!(m.ssrc, 0xa11c_e000);
    assert_eq!(m.packets, u64::from(PACKETS));
    assert_eq!(
        (m.sequence.lost, m.sequence.reordered, m.sequence.duplicates),
        (0, 0, 0)
    );
    assert_eq!(m.frames_per_packet, Some(48));
    assert_eq!(
        (m.sample_rate, m.sample_rate_from),
        (Some(48_000), RateFrom::Measured)
    );
    assert_eq!(m.ttl[0].value, 64);
    // A thread that sleeps is not a real-time sender, least of all on a
    // shared CI machine: its class is printed above, not asserted.
    assert!(s.sender_timing.is_some(), "{report}");
    assert!(m.ts_df.as_ref().is_some_and(|t| t.periods >= 1), "{report}");

    assert_eq!(report.ptp.len(), 1);
    let p = &report.ptp[0];
    assert_eq!(p.domain, DOMAIN);
    assert_eq!(p.messages.sync, 16);
    assert_eq!(p.messages.follow_up, 16);
    assert_eq!(p.messages.announce, 2);
    // The capture's clock and the sender's are the same clock: a Sync's
    // capture time less its stated time is the time from the clock read
    // to the capture, well under 5 ms.
    let offset = p.capture_minus_ptp_ns.expect("Syncs with their Follow_Ups");
    assert!((0..5_000_000).contains(&offset), "{offset}");
    let reference = s.time_reference.as_ref().expect("the PTP in the capture");
    assert_eq!(reference.kind, ReferenceKind::PtpInCapture);
    let latency = s.timestamp_latency.expect("a rate and a reference");
    assert!(latency.mean_ns.abs() < 5_000_000.0, "{latency:?}");
}
