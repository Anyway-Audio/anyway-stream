// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Every shape of stream this library can send, described: the SDP a
//! [`SendSession`] announces for each, made by opening the session on
//! loopback (nothing is sent but its announcement, to loopback).
//!
//! The shapes: AES67 L16 and L24 at 1 to 8 channels; every packet time
//! AES67-2023 names (125, 250, 333 µs, 1 and 4 ms); 44.1 and 96 kHz; the
//! six conformance levels of ST 2110-30 at their widest (A, B, C, AX, BX,
//! CX); a declared channel order and timestamp mode (ST 2110-30 6.2.2,
//! ST 2110-10 8.7); ST 2110-31 (AM824); a unicast destination; and a
//! stream on two legs (ST 2022-7, `a=group:DUP`). Each with every clock
//! it can be described with: the sender's own (`local`), a named PTP
//! grandmaster, a named grandmaster with traceable time on a second
//! line (ST 2110-10 8.2), and traceable time alone.
//!
//! Here each is checked to read back as the stream that was opened. With
//! `ANYWAY_SDP_SHAPES_DIR` set, each is also written there as a file,
//! with a `manifest.txt` of the options AMWA's SDPoker is to check it
//! with: `scripts/sdpoker.sh` does that, in a container. What SDPoker
//! found is pinned at the end of this file.

#![cfg(target_os = "linux")]

use std::fmt::Write as _;
use std::net::Ipv4Addr;

use anyway_stream::clock::ClockModel;
use anyway_stream::net;
use anyway_stream::proto::fmtp::{ChannelOrder, FormatParameters, TimestampMode};
use anyway_stream::proto::pcm::Encoding;
use anyway_stream::proto::ptp::ClockIdentity;
use anyway_stream::proto::sdp::{Duplicates, RefClock, Sdp, StreamInfo};
use anyway_stream::send_session::{SecondaryLeg, SendConfig, SendSession};

/// One description and how SDPoker is to check it.
struct Shape {
    name: String,
    /// SDPoker's options for it, beyond those every shape gets.
    options: Vec<&'static str>,
    text: String,
    /// What was opened, to compare the reading with.
    rate: u32,
    channels: u16,
    encoding: Encoding,
    frames: u32,
    legs: usize,
}

/// A stream to open.
struct Ask {
    name: &'static str,
    encoding: Encoding,
    rate: u32,
    channels: u16,
    frames: u32,
    parameters: FormatParameters,
    unicast: bool,
    two_legs: bool,
}

impl Ask {
    fn new(name: &'static str, encoding: Encoding, rate: u32, channels: u16, frames: u32) -> Ask {
        Ask {
            name,
            encoding,
            rate,
            channels,
            frames,
            parameters: FormatParameters::default(),
            unicast: false,
            two_legs: false,
        }
    }
}

fn asks() -> Vec<Ask> {
    let mut asks = Vec::new();
    // AES67-2023 7.1: L16 and L24 at 48 kHz, 1 ms, 1 to 8 channels.
    for (encoding, word) in [(Encoding::L24, "l24"), (Encoding::L16, "l16")] {
        for channels in 1..=8 {
            let name: &'static str =
                Box::leak(format!("aes67-{word}-48k-{channels}ch-1ms").into_boxed_str());
            asks.push(Ask::new(name, encoding, 48_000, channels, 48));
        }
    }
    // 7.2: every packet time named, at 48 kHz.
    for (frames, word) in [(6, "125us"), (12, "250us"), (16, "333us"), (192, "4ms")] {
        let name: &'static str = Box::leak(format!("aes67-l24-48k-2ch-{word}").into_boxed_str());
        asks.push(Ask::new(name, Encoding::L24, 48_000, 2, frames));
    }
    // 7.1: the rates a device should support too.
    asks.push(Ask::new(
        "aes67-l24-96k-2ch-1ms",
        Encoding::L24,
        96_000,
        2,
        96,
    ));
    asks.push(Ask::new(
        "aes67-l16-44k1-2ch-1ms",
        Encoding::L16,
        44_100,
        2,
        48,
    ));
    asks.push(Ask::new(
        "aes67-l24-44k1-2ch-1ms",
        Encoding::L24,
        44_100,
        2,
        48,
    ));
    // ST 2110-30 6.2.1, Table 2: each level at its widest.
    asks.push(Ask::new("st2110-30-level-a", Encoding::L24, 48_000, 8, 48));
    asks.push(Ask::new("st2110-30-level-b", Encoding::L24, 48_000, 8, 6));
    asks.push(Ask::new("st2110-30-level-c", Encoding::L24, 48_000, 64, 6));
    asks.push(Ask::new("st2110-30-level-ax", Encoding::L24, 96_000, 4, 96));
    asks.push(Ask::new("st2110-30-level-bx", Encoding::L24, 96_000, 8, 12));
    asks.push(Ask::new(
        "st2110-30-level-cx",
        Encoding::L24,
        96_000,
        32,
        12,
    ));
    // ST 2110-30 6.2.2 and ST 2110-10 8.7: what a sender may declare.
    let mut ordered = Ask::new("st2110-30-channel-order", Encoding::L24, 48_000, 8, 48);
    ordered.parameters.channel_order =
        Some(ChannelOrder::parse("SMPTE2110.(51,ST)").expect("a channel order"));
    ordered.parameters.timestamp_mode = Some(TimestampMode::Sampling);
    ordered.parameters.timestamp_delay_us = Some(1_000);
    asks.push(ordered);
    // ST 2110-31.
    asks.push(Ask::new("st2110-31-am824", Encoding::Am824, 48_000, 2, 48));
    // A unicast destination (AES67-2023 clause 10.1).
    let mut unicast = Ask::new("aes67-unicast", Encoding::L24, 48_000, 2, 48);
    unicast.unicast = true;
    asks.push(unicast);
    // ST 2022-7: two legs, described together (ST 2110-10 8.5).
    for (name, frames) in [("st2022-7-two-legs", 48), ("st2022-7-two-legs-125us", 6)] {
        let mut dup = Ask::new(name, Encoding::L24, 48_000, 2, frames);
        dup.two_legs = true;
        asks.push(dup);
    }
    asks
}

/// The clocks a description can name.
fn clocks() -> [(&'static str, RefClock, bool); 4] {
    let named = RefClock::Ptp {
        grandmaster: ClockIdentity([0x02, 0x00, 0x00, 0xff, 0xfe, 0x00, 0x00, 0x01]),
        domain: 110,
    };
    [
        ("local", RefClock::Local, false),
        ("ptp-named", named.clone(), false),
        ("ptp-named-traceable", named, true),
        ("ptp-traceable", RefClock::PtpTraceable, false),
    ]
}

fn write(
    stream: &StreamInfo,
    legs: Option<&Duplicates>,
    p: &FormatParameters,
    both: bool,
) -> String {
    let mut text = String::new();
    match (legs, both) {
        (Some(legs), true) => legs.write_sdp_traceable(&mut text, p),
        (Some(legs), false) => legs.write_sdp_with(&mut text, p),
        (None, true) => stream.write_sdp_traceable(&mut text, p),
        (None, false) => stream.write_sdp_with(&mut text, p),
    }
    .expect("a string takes it");
    text
}

fn shapes() -> Vec<Shape> {
    let mut shapes = Vec::new();
    for (n, ask) in asks().into_iter().enumerate() {
        let mut config = SendConfig::new("Anyway shapes", ask.channels);
        config.encoding = ask.encoding;
        config.sample_rate = ask.rate;
        config.frames_per_packet = ask.frames;
        config.format_parameters = ask.parameters.clone();
        config.session_id = Some(1_000 + n as u64);
        config.destination = Some(if ask.unicast {
            Ipv4Addr::new(127, 0, 0, 3)
        } else {
            Ipv4Addr::new(239, 69, 251, n as u8 + 1)
        });
        if ask.two_legs {
            let mut second = SecondaryLeg::new(Ipv4Addr::new(127, 0, 0, 2));
            second.destination = Some(Ipv4Addr::new(239, 69, 252, n as u8 + 1));
            config.secondary = Some(second);
        }
        let model = ClockModel::fixed(net::local_now_ns(), 1_797_000_000_000_000_000);
        let session = SendSession::open(Ipv4Addr::LOCALHOST, config, None, model)
            .unwrap_or_else(|error| panic!("{}: {error}", ask.name));
        let mut options = vec![if ask.unicast {
            "--unicast"
        } else {
            "--multicast"
        }];
        if ask.two_legs {
            options.push("--duplicate");
        }
        if ask.parameters.channel_order.is_some() {
            options.push("--channelOrder");
        }
        for (clock, ref_clock, both) in clocks() {
            let mut stream = session.stream().clone();
            stream.ref_clock = ref_clock.clone();
            let legs = session.duplicates().map(|legs| {
                let (mids, mut streams) = legs.clone().into_parts();
                for s in &mut streams {
                    s.ref_clock = ref_clock.clone();
                }
                Duplicates::new(mids, streams).expect("the same legs, another clock")
            });
            let mut text = write(&stream, legs.as_ref(), &ask.parameters, both);
            if ask.unicast {
                // As the session does for a unicast destination: no time
                // to live on its `c=` lines (RFC 8866 clause 5.7).
                text = text.replace("c=IN IP4 127.0.0.3/32\r\n", "c=IN IP4 127.0.0.3\r\n");
            }
            if clock == "local" {
                // The writer used here is the session's own.
                assert_eq!(text, session.description(), "{}", ask.name);
            }
            shapes.push(Shape {
                name: format!("{}-{clock}", ask.name),
                options: options.clone(),
                text,
                rate: ask.rate,
                channels: ask.channels,
                encoding: ask.encoding,
                frames: ask.frames,
                legs: if ask.two_legs { 2 } else { 1 },
            });
        }
    }
    shapes
}

#[test]
fn every_shape_sent_reads_back_as_it_was_opened() {
    let shapes = shapes();
    assert_eq!(shapes.len(), 4 * 34);
    let dir = std::env::var_os("ANYWAY_SDP_SHAPES_DIR").map(std::path::PathBuf::from);
    let mut manifest = String::new();
    for shape in &shapes {
        let name = &shape.name;
        // RFC 8866 clause 5: every line ends CRLF, none is empty.
        assert!(shape.text.ends_with("\r\n"), "{name}");
        for line in shape.text.split_terminator("\r\n") {
            assert!(
                !line.is_empty() && !line.contains(['\r', '\n']),
                "{name}: {line:?}"
            );
            assert_eq!(line.as_bytes()[1], b'=', "{name}: {line:?}");
        }
        let sdp = Sdp::parse(&shape.text).unwrap_or_else(|e| panic!("{name}: {e}"));
        let streams = sdp.streams();
        assert_eq!(streams.len(), shape.legs, "{name}");
        for s in &streams {
            assert_eq!(
                (s.sample_rate, s.channels, s.encoding, s.frames_per_packet),
                (shape.rate, shape.channels, shape.encoding, shape.frames),
                "{name}"
            );
        }
        let groups = sdp.duplicates();
        assert_eq!(groups.len(), shape.legs - 1, "{name}");
        assert!(groups.iter().all(|g| g.is_ok()), "{name}");
        writeln!(manifest, "{name}.sdp {}", shape.options.join(" ")).unwrap();
        if let Some(dir) = &dir {
            std::fs::write(dir.join(format!("{name}.sdp")), &shape.text).expect("written");
        }
    }
    if let Some(dir) = &dir {
        std::fs::write(dir.join("manifest.txt"), manifest).expect("written");
    }
}
