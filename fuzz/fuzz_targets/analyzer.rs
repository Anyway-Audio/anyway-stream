// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! `anyway_analyzer`: a capture file's bytes (pcap or pcapng), or frames
//! given one by one with arbitrary times, link types and a session
//! description, then the report and its text.
//!
//! Never panics, whatever the file or the frames hold; the report's
//! counts add up (every frame given is counted once), and it serialises.

#![no_main]

use anyway_analyzer::{analyze_capture, Analyzer, LinkType, Options};
use libfuzzer_sys::fuzz_target;

const SDP: &str =
    "v=0\r\no=- 1 1 IN IP4 192.0.2.10\r\ns=Fuzz\r\nc=IN IP4 239.69.1.1/32\r\nt=0 0\r\n\
m=audio 5004 RTP/AVP 97\r\na=rtpmap:97 L24/48000/2\r\na=ptime:1\r\n\
a=ts-refclk:ptp=IEEE1588-2008:02-00-00-FF-FE-00-00-01:110\r\na=mediaclk:direct=0\r\n";

fuzz_target!(|data: &[u8]| {
    let [mode, rest @ ..] = data else {
        return;
    };
    if mode & 1 == 0 {
        // A capture file, with and without a description to hold it against.
        let descriptions: &[&str] = if mode & 2 == 0 { &[] } else { &[SDP] };
        if let Ok(report) = analyze_capture(rest, descriptions, Options::default()) {
            let _ = report.to_string();
            let _ = report.verdicts();
        }
        return;
    }
    // Frames: two bytes of time step (signed, in units of 31.25 µs), one
    // of link type, two of length, then the frame.
    let mut analyzer = Analyzer::new(Options::default());
    if mode & 2 != 0 {
        let _ = analyzer.describe(SDP);
    }
    let mut time_ns: i64 = 1_797_897_600_000_000_000;
    let mut frames = 0u64;
    let mut rest = rest;
    while let [step_high, step_low, link, len_high, len_low, tail @ ..] = rest {
        time_ns += i64::from(i16::from_be_bytes([*step_high, *step_low])) * 31_250;
        let len = usize::from(u16::from_be_bytes([*len_high, *len_low]) % 2048).min(tail.len());
        let (frame, next) = tail.split_at(len);
        rest = next;
        frames += 1;
        match LinkType::from_number(u32::from(*link) % 8 * 38) {
            Some(link) => analyzer.frame(link, time_ns, frame),
            None => match link % 3 {
                0 => analyzer.frame(LinkType::Ethernet, time_ns, frame),
                1 => analyzer.frame(LinkType::RawIp, time_ns, frame),
                _ => analyzer.unknown_link(time_ns),
            },
        }
    }
    let report = analyzer.report();
    let c = &report.capture;
    assert_eq!(c.frames, frames);
    assert_eq!(
        c.frames,
        c.datagrams + c.not_ip + c.not_udp + c.fragments + c.truncated + c.unknown_link
    );
    assert_eq!(
        c.datagrams,
        c.rtp + c.ptp + c.ptp_unreadable + c.sap + c.other_udp + c.flows_not_followed
    );
    let _ = report.to_string();
});
