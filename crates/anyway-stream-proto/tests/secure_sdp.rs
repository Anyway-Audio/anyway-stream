// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The readers and the writer added for protected streams (SRTP with keys
//! carried by `a=key-mgmt`, RFC 4567): the media section a stream came
//! from, its transport profile, its key management lines, one of its
//! attributes, and a description written with `RTP/SAVP`. What
//! `Sdp::streams` and `Sdp::left_out` give is unchanged: a protected
//! stream is still left out of `streams`.

use std::net::Ipv4Addr;

use anyway_stream_proto::pcm::Encoding;
use anyway_stream_proto::sdp::{Limit, RefClock, Sdp, StreamInfo, SDP_AUTH_ATTRIBUTE};

const MIKEY: &str = "AQAFgBEiM0QBAA==";

/// A protected stream as a Anyway Stream sender announces it, with a session
/// level `a=key-mgmt` line as well (read after the media-level one).
fn protected() -> String {
    format!(
        "v=0\r\n\
         o=- 7 9 IN IP4 192.0.2.10\r\n\
         s=Studio A\r\n\
         c=IN IP4 239.69.1.2/32\r\n\
         t=0 0\r\n\
         a=key-mgmt:mikey SESSIONLEVEL\r\n\
         m=audio 5004 RTP/SAVP 97\r\n\
         a=rtpmap:97 L24/48000/2\r\n\
         a=ptime:1\r\n\
         a=ts-refclk:ptp=IEEE1588-2008:traceable\r\n\
         a=mediaclk:direct=0\r\n\
         a=key-mgmt:mikey {MIKEY}\r\n\
         a={SDP_AUTH_ATTRIBUTE}:QUJD\r\n"
    )
}

/// A plain stream and a protected one in one description.
const MIXED: &str = "v=0\r\n\
    o=- 1 1 IN IP4 192.0.2.20\r\n\
    s=Two\r\n\
    c=IN IP4 239.69.1.3/32\r\n\
    t=0 0\r\n\
    m=audio 5004 RTP/AVP 96\r\n\
    a=rtpmap:96 L24/48000/2\r\n\
    m=audio 5006 RTP/SAVP 97\r\n\
    a=rtpmap:97 L24/48000/8\r\n\
    a=key-mgmt:mikey QUJD\r\n";

fn stream() -> StreamInfo {
    StreamInfo {
        name: "Studio A".into(),
        origin: Ipv4Addr::new(192, 0, 2, 10),
        session_id: 7,
        session_version: 9,
        destination: Ipv4Addr::new(239, 69, 1, 2),
        port: 5004,
        ttl: 32,
        payload_type: 97,
        encoding: Encoding::L24,
        sample_rate: 48_000,
        channels: 2,
        frames_per_packet: 48,
        ref_clock: RefClock::PtpTraceable,
        media_clock_offset: Some(0),
        source: None,
    }
}

#[test]
fn a_protected_stream_is_still_left_out_of_streams() {
    let sdp = Sdp::parse(&protected()).unwrap();
    assert!(sdp.streams().is_empty());
    let left = sdp.left_out();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].limit, Limit::Protected);
}

#[test]
fn protected_streams_gives_the_stream_and_its_profile_and_key_lines() {
    let sdp = Sdp::parse(&protected()).unwrap();
    let streams = sdp.protected_streams();
    assert_eq!(streams.len(), 1);
    let s = &streams[0];
    assert_eq!(s, &stream());
    assert_eq!(sdp.protocol_of(s), Some("RTP/SAVP"));
    // Media level first, then session level (RFC 4567 3.1).
    assert_eq!(
        sdp.key_mgmt(s),
        vec![("mikey", MIKEY), ("mikey", "SESSIONLEVEL")]
    );
    assert_eq!(sdp.attribute_of(s, SDP_AUTH_ATTRIBUTE), Some("QUJD"));
    assert_eq!(sdp.attribute_of(s, "ptime"), Some("1"));
    assert_eq!(sdp.attribute_of(s, "no-such"), None);
    let media = sdp.media_of(s).unwrap();
    assert_eq!(media.port, 5004);
}

#[test]
fn each_stream_of_a_mixed_description_maps_to_its_own_section() {
    let sdp = Sdp::parse(MIXED).unwrap();
    let plain = sdp.streams();
    assert_eq!(plain.len(), 1);
    assert_eq!(sdp.protocol_of(&plain[0]), Some("RTP/AVP"));
    assert!(sdp.key_mgmt(&plain[0]).is_empty());

    let protected = sdp.protected_streams();
    assert_eq!(protected.len(), 1);
    assert_eq!(protected[0].port, 5006);
    assert_eq!(protected[0].channels, 8);
    assert_eq!(sdp.protocol_of(&protected[0]), Some("RTP/SAVP"));
    assert_eq!(sdp.key_mgmt(&protected[0]), vec![("mikey", "QUJD")]);
}

#[test]
fn a_stream_from_another_description_has_no_section() {
    let sdp = Sdp::parse(MIXED).unwrap();
    let other = stream();
    assert!(sdp.media_of(&other).is_none());
    assert_eq!(sdp.protocol_of(&other), None);
    assert!(sdp.key_mgmt(&other).is_empty());
    assert_eq!(sdp.attribute_of(&other, "rtpmap"), None);
}

#[test]
fn a_plain_profile_other_than_avp_is_not_a_protected_stream() {
    let text = MIXED.replace("RTP/SAVP", "RTP/AVPF");
    let sdp = Sdp::parse(&text).unwrap();
    // Left out as protected (it carries key-mgmt), but its profile is not
    // one with SRTP: not offered as a protected stream either.
    assert!(sdp.protected_streams().is_empty());
}

#[test]
fn a_protected_stream_over_a_limit_is_not_offered() {
    let text = MIXED.replace("L24/48000/8", "L24/768000/8");
    let sdp = Sdp::parse(&text).unwrap();
    assert!(sdp.protected_streams().is_empty());
}

#[test]
fn key_mgmt_lines_without_data_are_skipped() {
    let text = MIXED.replace(
        "a=key-mgmt:mikey QUJD\r\n",
        "a=key-mgmt:mikey\r\na=key-mgmt\r\na=key-mgmt: \r\na=key-mgmt:mikey  QUJD \r\n",
    );
    let sdp = Sdp::parse(&text).unwrap();
    let s = &sdp.protected_streams()[0];
    assert_eq!(sdp.key_mgmt(s), vec![("mikey", "QUJD")]);
}

#[test]
fn a_key_mgmt_line_of_more_than_two_words_is_skipped_not_cut() {
    // RFC 4567 3.1: a protocol identifier and its data, base64 with no
    // spaces. A third word means the line is not that: the whole line is
    // skipped, so no reader takes half of it.
    let text = MIXED.replace(
        "a=key-mgmt:mikey QUJD\r\n",
        "a=key-mgmt:mikey QUJD EXTRA\r\na=key-mgmt:mikey QU JD\r\na=key-mgmt:mikey REFM\r\n",
    );
    let sdp = Sdp::parse(&text).unwrap();
    let s = &sdp.protected_streams()[0];
    assert_eq!(sdp.key_mgmt(s), vec![("mikey", "REFM")]);
}

#[test]
fn the_secure_writer_reads_back_as_the_same_protected_stream() {
    let s = stream();
    let mut text = String::new();
    s.write_sdp_secure(&mut text, MIKEY, "QUJD").unwrap();
    assert!(text.contains("m=audio 5004 RTP/SAVP 97\r\n"), "{text}");
    assert!(text.contains(&format!("a=key-mgmt:mikey {MIKEY}\r\n")));
    assert!(text.contains(&format!("a={SDP_AUTH_ATTRIBUTE}:QUJD\r\n")));

    let sdp = Sdp::parse(&text).unwrap();
    assert!(sdp.streams().is_empty());
    let back = sdp.protected_streams();
    assert_eq!(back, vec![s.clone()]);
    assert_eq!(sdp.protocol_of(&back[0]), Some("RTP/SAVP"));
    assert_eq!(sdp.key_mgmt(&back[0]), vec![("mikey", MIKEY)]);
    assert_eq!(sdp.attribute_of(&back[0], SDP_AUTH_ATTRIBUTE), Some("QUJD"));

    // Everything but the profile and the two lines is what write_sdp gives,
    // less write_sdp's media-level `c=`: a protected description keeps its
    // one `c=` at session level, where the tag covers it.
    let written = s.to_sdp();
    let lines: Vec<&str> = written.lines().collect();
    let m = lines.iter().position(|l| l.starts_with("m=")).unwrap();
    assert!(lines[m + 1].starts_with("c="), "{lines:?}");
    let plain: String = lines
        .iter()
        .enumerate()
        .filter(|&(i, _)| i != m + 1)
        .map(|(_, l)| format!("{l}\r\n"))
        .collect();
    assert!(plain.contains("RTP/AVP 97") && !plain.contains("SAVP"));
    let stripped: String = text
        .replace("RTP/SAVP", "RTP/AVP")
        .lines()
        .filter(|l| !l.starts_with("a=key-mgmt") && !l.starts_with("a=x-anyway"))
        .map(|l| format!("{l}\r\n"))
        .collect();
    assert_eq!(stripped, plain);
}

#[test]
fn the_secure_writer_refuses_values_that_are_not_base64() {
    let s = stream();
    for bad in ["", "AB\r\na=x", "AB CD", "AB\nCD", "ÄB", "AB:C"] {
        let mut out = String::new();
        assert!(
            s.write_sdp_secure(&mut out, bad, "QUJD").is_err(),
            "{bad:?}"
        );
        let mut out = String::new();
        assert!(s.write_sdp_secure(&mut out, MIKEY, bad).is_err(), "{bad:?}");
    }
}
