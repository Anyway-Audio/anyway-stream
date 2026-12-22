// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Writes the seed corpus: `cargo run --example make_seeds -- corpus`
//! from `fuzz/`. Every input is one of the repository's own unit-test
//! examples (documentation addresses and made-up clock identities only),
//! written as the crates themselves write it where a writer exists.

use anyway_dns::{self as message, wire};
use anyway_link_core::wire::{self as link, MAX_BYTES};
use anyway_stream_proto::ptp::{self, Announce, ClockIdentity, Header, Message, PortIdentity};
use anyway_stream_proto::rtp::{RtpHeader, HEADER_LEN};
use anyway_stream_proto::sap;
use std::net::Ipv4Addr;
use std::path::PathBuf;

// From anyway-stream-proto's src/sdp.rs tests and tests/hostile.rs.
const DANTE: &str = "v=0\r\n\
    o=- 1311738121 1311738121 IN IP4 192.0.2.50\r\n\
    s=Stagebox : 2\r\n\
    c=IN IP4 239.69.83.67/32\r\n\
    t=0 0\r\n\
    a=keywds:Dante\r\n\
    m=audio 5004 RTP/AVP 97\r\n\
    i=2 channels: Left, Right\r\n\
    a=recvonly\r\n\
    a=rtpmap:97 L24/48000/2\r\n\
    a=ptime:1\r\n\
    a=ts-refclk:ptp=IEEE1588-2008:00-1D-C1-FF-FE-12-34-56:0\r\n\
    a=mediaclk:direct=142410716\r\n";

const RAVENNA: &str = "v=0\n\
    o=- 5 7 IN IP4 198.51.100.9\n\
    s=Console out\n\
    t=0 0\n\
    a=clock-domain:PTPv2 0\n\
    a=ts-refclk:ptp=IEEE1588-2008:traceable\n\
    a=mediaclk:direct=0 rate=48000/1\n\
    m=audio 5004/1 RTP/AVP 98\n\
    c=IN IP4 239.1.2.3/15\n\
    a=source-filter: incl IN IP4 239.1.2.3 198.51.100.9\n\
    a=rtpmap:98 L24/48000/8\n\
    a=framecount:6\n\
    a=ptime:0.125\n\
    a=sync-time:0\n\
    m=video 6000 RTP/AVP 100\n\
    a=rtpmap:100 raw/90000\n";

const DUP: &str = "v=0\r\n\
    o=- 77 5 IN IP4 192.0.2.50\r\n\
    s=Pair\r\n\
    t=0 0\r\n\
    a=group:DUP primary secondary\r\n\
    m=audio 5004 RTP/AVP 97\r\n\
    c=IN IP4 239.69.1.1/32\r\n\
    a=rtpmap:97 L24/48000/2\r\n\
    a=ptime:1\r\n\
    a=mediaclk:direct=1000\r\n\
    a=source-filter: incl IN IP4 239.69.1.1 192.0.2.50\r\n\
    a=mid:primary\r\n\
    m=audio 5006 RTP/AVP 97\r\n\
    c=IN IP4 239.69.2.1/32\r\n\
    a=rtpmap:97 L24/48000/2\r\n\
    a=ptime:1\r\n\
    a=mediaclk:direct=1000\r\n\
    a=source-filter: incl IN IP4 239.69.2.1 198.51.100.50\r\n\
    a=mid:secondary\r\n";

const SAP_SDP: &str = "v=0\r\no=- 1 1 IN IP4 192.0.2.5\r\ns=Test\r\n";

// From anyway-stream-proto's src/rtsp.rs tests.
const RTSP_TWO: &[u8] = b"RTSP/1.0 200 OK\r\nCSeq: 3\r\ncontent-type: application/sdp\r\n\
    Content-Length: 9\r\n\r\nv=0\r\ns=x\nRTSP/1.0 404 Not Found\r\nCSeq: 4\r\n\r\n";

fn put(root: &std::path::Path, target: &str, name: &str, bytes: &[u8]) {
    let dir = root.join(target);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(name), bytes).unwrap();
}

fn port(last: u8) -> PortIdentity {
    PortIdentity {
        clock: ClockIdentity([0x00, 0x1d, 0xc1, 0xff, 0xfe, 0x12, 0x34, last]),
        port: 1,
    }
}

fn main() {
    let root: PathBuf = std::env::args_os()
        .nth(1)
        .expect("usage: make_seeds <corpus directory>")
        .into();

    for (name, text) in [("dante", DANTE), ("ravenna", RAVENNA), ("dup", DUP)] {
        put(&root, "sdp", name, text.as_bytes());
    }
    put(&root, "sdp", "sap_payload", SAP_SDP.as_bytes());

    let from = link::Description::new("Studio B");
    let hello = link::Message::Hello {
        link: 1,
        call: 2,
        cookie: 3,
        from,
    };
    let state = link::Message::State {
        session: 1,
        state: link::State::default(),
    };
    for (name, message) in [("hello", hello), ("state", state)] {
        let mut bytes = [0; MAX_BYTES];
        let length = message.write(&mut bytes);
        put(&root, "link", name, &bytes[..length]);
    }

    // Steps of the target: a link that runs, moves to another port and goes
    // on; and audio with a gap, asked for, repaired and played.
    let moves = [[8, 6, 64], [10, 0, 0], [14, 0, 1], [8, 6, 64], [9, 0, 0]];
    put(&root, "link", "moves", &moves.repeat(3).concat());
    let gap = [
        [0, 0, 4],
        [0, 0, 8],
        [8, 0, 40],
        [3, 0, 40],
        [0, 0, 1],
        [2, 0, 60],
    ];
    let sent = [[4, 0, 39], [5, 0, 20], [5, 0, 21], [7, 0, 0]];
    put(
        &root,
        "link",
        "repairs",
        &[gap.concat(), sent.concat()].concat(),
    );

    let origin = Ipv4Addr::new(192, 0, 2, 50);
    put(
        &root,
        "sap",
        "announce",
        &sap::write(false, 0xabcd, origin, DANTE),
    );
    put(
        &root,
        "sap",
        "deletion",
        &sap::write(true, 0xabcd, origin, SAP_SDP),
    );
    // No MIME type, IPv6 origin, and one authentication word.
    let mut v6 = vec![0x30, 1, 0x12, 0x34];
    v6.extend_from_slice(&[0x20, 0x01, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    v6.extend_from_slice(&[0; 4]);
    v6.extend_from_slice(SAP_SDP.as_bytes());
    put(&root, "sap", "ipv6_no_mime", &v6);

    let header = RtpHeader {
        marker: true,
        payload_type: 97,
        sequence: 513,
        timestamp: 142_410_716,
        ssrc: 0x0102_0304,
    };
    let mut rtp = vec![0u8; HEADER_LEN + 12];
    header.write(&mut rtp);
    put(&root, "rtp", "header_and_payload", &rtp);
    // Version 2 with padding, two CSRCs and an extension of one word.
    let mut ext = vec![0xb2, 0x61, 0, 1, 0, 0, 0, 2, 0, 0, 0, 3];
    ext.extend_from_slice(&[0; 8]);
    ext.extend_from_slice(&[0xbe, 0xde, 0, 1, 0, 0, 0, 0]);
    ext.extend_from_slice(&[1, 2, 3, 0, 0, 3]);
    put(&root, "rtp", "csrc_extension_padding", &ext);

    let h = |message_type| Header {
        message_type,
        domain: 0,
        flags: 0x0200,
        correction: 65_536,
        source: port(0x56),
        sequence_id: 9,
        log_interval: 0,
    };
    let messages = [
        (
            "sync",
            Message::Sync {
                origin_ns: 1_000_000_123,
            },
        ),
        (
            "delay_req",
            Message::DelayReq {
                origin_ns: 2_000_000_000,
            },
        ),
        (
            "follow_up",
            Message::FollowUp {
                precise_origin_ns: 3_000_000_456,
            },
        ),
        (
            "delay_resp",
            Message::DelayResp {
                receive_ns: 4_000_000_789,
                requesting: port(0x57),
            },
        ),
        (
            "announce",
            Message::Announce(Announce {
                origin_ns: 5_000_000_000,
                utc_offset: 37,
                priority1: 128,
                clock_class: 6,
                clock_accuracy: 0x21,
                variance: 0x4e5d,
                priority2: 128,
                grandmaster: port(0x56).clock,
                steps_removed: 1,
                time_source: 0x20,
            }),
        ),
    ];
    for (name, message) in &messages {
        let bytes = ptp::write(&h(0), message).unwrap();
        put(&root, "ptp", name, &bytes);
    }

    put(&root, "rtsp", "two_responses", RTSP_TWO);
    put(&root, "rtsp", "http_not_rtsp", b"HTTP/1.1 200 OK\r\n\r\n");
    put(
        &root,
        "rtsp",
        "cut_short",
        b"RTSP/1.0 200 OK\r\nCSeq: 3\r\n",
    );
    put(
        &root,
        "rtsp",
        "bad_length",
        b"RTSP/1.0 200 OK\r\nContent-Length: x\r\n\r\n",
    );

    // From anyway-dns's src/wire.rs tests: a RAVENNA browse answer.
    let service = wire::Name::new("_ravenna_session._sub._rtsp._tcp.local");
    let instance = wire::Name::instance("Stage Left. Mix 1", &wire::Name::new("_rtsp._tcp.local"));
    let host = wire::Name::new("console.example");
    let rec = |name: wire::Name, data| wire::Record {
        name,
        ttl: 4500,
        cache_flush: false,
        data,
    };
    let answer = wire::Message {
        id: 7,
        response: true,
        questions: vec![wire::Question {
            name: service.clone(),
            record_type: message::TYPE_PTR,
            unicast_response: true,
        }],
        records: vec![
            rec(service, wire::RecordData::Ptr(instance.clone())),
            rec(
                instance.clone(),
                wire::RecordData::Srv {
                    priority: 0,
                    weight: 0,
                    port: 8554,
                    target: host.clone(),
                },
            ),
            rec(
                instance.clone(),
                wire::RecordData::Txt(vec!["txtvers=1".into(), "kind=mix".into()]),
            ),
            rec(host, wire::RecordData::A(Ipv4Addr::new(198, 51, 100, 9))),
        ],
        ..wire::Message::default()
    };
    let query = wire::Message {
        id: 0x1234,
        recursion_desired: true,
        udp_payload_size: Some(4096),
        ..wire::Message::query(&[(
            &wire::Name::new("_rtsp._tcp.example.com"),
            message::TYPE_PTR,
        )])
    };
    // The same two, for both codecs: the bytes are the same format.
    for (name, m) in [("answer", &answer), ("query_edns", &query)] {
        let bytes = m.write().unwrap();
        put(&root, "dns_wire", name, &bytes);
        put(&root, "dns_message", name, &bytes);
    }
    // A name made of a pointer to itself (the "looping" test).
    let looping = [0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0xc0, 12, 0, 1, 0, 1];
    put(&root, "dns_wire", "looping_name", &looping);
    put(&root, "dns_message", "looping_name", &looping);

    // anyway-dns's own codec, with an AAAA, an NSEC and a TXT.
    let name = |t: &str| message::Name::new(t).unwrap();
    let mut full = message::Message::response();
    full.questions.push(message::Question::new(
        name("console.example"),
        message::TYPE_ANY,
    ));
    full.answers.push(message::Record::new(
        name("console.example"),
        120,
        message::RecordData::Aaaa("2001:db8::1".parse().unwrap()),
    ));
    full.answers.push(message::Record::new(
        name("console.example"),
        120,
        message::RecordData::Nsec {
            next: name("console.example"),
            types: vec![1, 28],
        },
    ));
    full.answers.push(message::Record::new(
        name("mix._rtsp._tcp.local"),
        4500,
        message::RecordData::Txt(message::Txt::new(["txtvers=1", "kind=mix"]).unwrap()),
    ));
    let bytes = full.write().unwrap();
    put(&root, "dns_message", "aaaa_nsec_txt", &bytes);
    put(&root, "dns_wire", "aaaa_nsec_txt", &bytes);
}
