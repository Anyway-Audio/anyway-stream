// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Input made to break the readers of RTP, SAP, SDP, PTP and RTSP: cut at
//! every byte, lengths and counts that promise more than is there, the
//! largest values the fields hold, and a few thousand random changes to
//! real messages from a fixed seed. Each is refused with a reason or read;
//! none panics, and what reading one sets aside is bounded by its length
//! (counted by an allocator that keeps per-thread totals, so tests running
//! side by side do not count each other).

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::net::Ipv4Addr;

use paradiso_proto::ptp::{self, Announce, ClockIdentity, Header, Message, PortIdentity, PtpError};
use paradiso_proto::rtp::{RtpError, RtpHeader, RtpPacket};
use paradiso_proto::rtsp::{Response, RtspError};
use paradiso_proto::sap::{self, SapError, SapPacket};
use paradiso_proto::sdp::{self, Sdp};

struct Counting;

thread_local! {
    static LIVE: Cell<usize> = const { Cell::new(0) };
    static PEAK: Cell<usize> = const { Cell::new(0) };
    static TOTAL: Cell<usize> = const { Cell::new(0) };
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = LIVE.try_with(|live| {
            let _ = TOTAL.try_with(|total| total.set(total.get() + layout.size()));
            live.set(live.get() + layout.size());
            let _ = PEAK.try_with(|peak| peak.set(peak.get().max(live.get())));
        });
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        let _ = LIVE.try_with(|live| live.set(live.get().saturating_sub(layout.size())));
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// The most bytes `f` holds at once beyond what was held before it.
fn peak_of<T>(f: impl FnOnce() -> T) -> usize {
    let base = LIVE.with(Cell::get);
    PEAK.with(|peak| peak.set(base));
    let result = f();
    let peak = PEAK.with(Cell::get) - base;
    drop(result);
    peak
}

/// The bytes `f` asks for in all, whether or not it holds them at once:
/// a measure of the work it does (each copy of a string counts).
fn total_of<T>(f: impl FnOnce() -> T) -> usize {
    let base = TOTAL.with(Cell::get);
    let result = f();
    let total = TOTAL.with(Cell::get) - base;
    drop(result);
    total
}

/// What reading `len` bytes may set aside: every reader here makes at
/// most a few small values per input byte (an SDP attribute of four bytes,
/// `a=x\n`, is two `String`s and a `Vec` slot), and the vectors that hold
/// them may double.
fn allowed(len: usize) -> usize {
    64 * len + 8192
}

/// A small, fixed-seed generator (xorshift64*), so every run tries the
/// same cases and a failure can be repeated.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

/// `valid` changed in one to four places: a byte set to a random value or
/// to 0x00 or 0xff, a byte dropped or put in, the end cut off, or a stretch
/// repeated (which in text repeats lines, and in binary makes counts and
/// lengths disagree with what follows).
fn mutate(valid: &[u8], rng: &mut Rng) -> Vec<u8> {
    let mut bytes = valid.to_vec();
    for _ in 0..1 + rng.below(4) {
        let at = rng.below(bytes.len() + 1);
        match rng.below(7) {
            0 if at < bytes.len() => bytes[at] = rng.next() as u8,
            1 if at < bytes.len() => bytes[at] = 0xff,
            2 if at < bytes.len() => bytes[at] = 0,
            3 if at < bytes.len() => {
                bytes.remove(at);
            }
            4 => bytes.insert(at, rng.next() as u8),
            5 => bytes.truncate(at),
            _ => {
                let len = rng.below(64).min(bytes.len() - at.min(bytes.len()));
                let stretch: Vec<u8> = bytes[at.min(bytes.len())..][..len].to_vec();
                for _ in 0..1 + rng.below(8) {
                    bytes.splice(at..at, stretch.iter().copied());
                }
            }
        }
    }
    bytes
}

const CASES: usize = 5000;

/// Runs `read` on every cut of `valid` and on [`CASES`] changes of it,
/// checking that what it holds stays within [`allowed`].
fn hammer(name: &str, valid: &[u8], seed: u64, mut read: impl FnMut(&[u8])) {
    for cut in 0..=valid.len() {
        let bytes = &valid[..cut];
        let peak = peak_of(|| read(bytes));
        assert!(
            peak <= allowed(bytes.len()),
            "{name}: cut at {cut} held {peak} bytes"
        );
    }
    let mut rng = Rng(seed);
    for case in 0..CASES {
        let bytes = mutate(valid, &mut rng);
        let peak = peak_of(|| read(&bytes));
        assert!(
            peak <= allowed(bytes.len()),
            "{name}: case {case} ({} bytes) held {peak} bytes: {bytes:02x?}",
            bytes.len()
        );
    }
}

// RTP.

fn rtp_packet() -> Vec<u8> {
    let mut buf = vec![0u8; 12];
    RtpHeader {
        marker: true,
        payload_type: 97,
        sequence: 0xfffe,
        timestamp: 0xdead_beef,
        ssrc: 0x1234_5678,
    }
    .write(&mut buf);
    buf[0] |= 0x20 | 0x10 | 0x02; // padding, extension, two CSRC
    buf.extend_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
    buf.extend_from_slice(&[0xbe, 0xde, 0, 1, 9, 9, 9, 9]);
    buf.extend_from_slice(&[0x11; 12]); // two L24 stereo frames
    buf.extend_from_slice(&[0, 0, 3]);
    buf
}

#[test]
fn rtp_never_panics_and_refuses_what_overruns() {
    let valid = rtp_packet();
    assert_eq!(RtpPacket::parse(&valid).unwrap().payload, &[0x11; 12]);
    hammer("RTP", &valid, 0x5eed_0001, |bytes| {
        if let Ok(packet) = RtpPacket::parse(bytes) {
            // What it gives is inside what it was given.
            assert!(packet.payload.len() <= bytes.len());
        }
    });

    let mut most = valid.clone();
    most[0] = 0x80 | 0x0f; // fifteen CSRC promised, two present
    assert_eq!(RtpPacket::parse(&most[..20]), Err(RtpError::Truncated));
    let mut long_extension = valid.clone();
    long_extension[22..24].copy_from_slice(&[0xff, 0xff]);
    assert_eq!(RtpPacket::parse(&long_extension), Err(RtpError::Truncated));
    let mut padding = valid.clone();
    *padding.last_mut().unwrap() = 0xff;
    assert_eq!(RtpPacket::parse(&padding), Err(RtpError::BadPadding));
    // Padding that takes the whole payload leaves none; that is read.
    let mut all_padding = valid[..28].to_vec();
    all_padding[0] = 0x80 | 0x20 | 0x10 | 0x02;
    all_padding.extend_from_slice(&[0, 0, 3]);
    assert_eq!(
        RtpPacket::parse(&all_padding).unwrap().payload,
        &[] as &[u8]
    );
    for version in [0u8, 1, 3] {
        let mut wrong = valid.clone();
        wrong[0] = (wrong[0] & 0x3f) | (version << 6);
        assert_eq!(RtpPacket::parse(&wrong), Err(RtpError::BadVersion(version)));
    }
    assert_eq!(RtpPacket::parse(&[]), Err(RtpError::Truncated));
}

// SAP.

const SDP_TEXT: &str = "v=0\r\n\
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
    a=mediaclk:direct=142410716\r\n\
    a=source-filter: incl IN IP4 239.69.83.67 192.0.2.50\r\n";

#[test]
fn sap_never_panics_and_refuses_what_overruns() {
    let valid = sap::write(false, 0xabcd, Ipv4Addr::new(192, 0, 2, 50), SDP_TEXT);
    assert_eq!(SapPacket::parse(&valid).unwrap().payload, SDP_TEXT);
    hammer("SAP", &valid, 0x5eed_0002, |bytes| {
        if let Ok(packet) = SapPacket::parse(bytes) {
            assert!(packet.payload.len() <= bytes.len());
            // And what it carries is read on, as the directory does.
            if let Ok(sdp) = Sdp::parse(packet.payload) {
                let _ = sdp.streams();
            }
        }
    });

    // The most authentication data the header can promise, none present.
    let mut auth = valid.clone();
    auth[1] = 0xff;
    assert_eq!(SapPacket::parse(&auth[..100]), Err(SapError::Truncated));
    // An IPv6 origin promised, four bytes of it present.
    assert_eq!(
        SapPacket::parse(&[0x30, 0, 0, 1, 192, 0, 2, 50]),
        Err(SapError::Truncated)
    );
    let mut not_text = valid.clone();
    not_text.extend_from_slice(&[0xff, 0xfe]);
    assert_eq!(SapPacket::parse(&not_text), Err(SapError::NotText));
    let mut compressed = valid.clone();
    compressed[0] |= 0x01;
    assert_eq!(SapPacket::parse(&compressed), Err(SapError::Unsupported));
    // Nothing after the header is an empty payload, read as such.
    assert_eq!(SapPacket::parse(&valid[..8]).unwrap().payload, "");
}

// SDP.

#[test]
fn sdp_never_panics_and_holds_no_more_than_its_length() {
    let valid = SDP_TEXT.as_bytes();
    assert_eq!(Sdp::parse(SDP_TEXT).unwrap().streams().len(), 1);
    hammer("SDP", valid, 0x5eed_0003, |bytes| {
        let text = String::from_utf8_lossy(bytes);
        if let Ok(sdp) = Sdp::parse(&text) {
            read_groups(&sdp);
            for stream in sdp.streams() {
                assert!(stream.sample_rate >= 1 && stream.sample_rate <= sdp::MAX_SAMPLE_RATE);
                assert!(stream.channels >= 1);
                assert!(
                    sdp::ring_bytes(stream.sample_rate, stream.channels) <= sdp::MAX_RING_BYTES
                );
                assert!(
                    stream.frames_per_packet >= 1 && stream.frames_per_packet <= stream.sample_rate
                );
                let _ = stream.packet_time_us();
                let _ = stream.to_sdp();
            }
        }
    });
}

/// Reads what the description says of groups, checking the bounds.
fn read_groups(sdp: &Sdp) {
    for group in sdp.groups() {
        assert!(group.mids.len() <= sdp::MAX_MEDIA);
        assert!(group.mids.iter().all(|m| m.len() <= sdp::MAX_MID_LEN));
    }
    for d in sdp.duplicates().into_iter().flatten() {
        assert!(d.streams().len() >= 2 && d.streams().len() <= sdp::MAX_MEDIA);
        assert_eq!(d.mids().len(), d.streams().len());
        // What was read is written, and reads back the same.
        let text = d.to_sdp();
        assert_eq!(Sdp::parse(&text).unwrap().duplicates(), [Ok(d)], "{text}");
    }
    for media in &sdp.media {
        let _ = media.mid();
    }
}

const DUP_TEXT: &str = "v=0\r\n\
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

#[test]
fn sdp_groups_never_panic_and_hold_no_more_than_their_length() {
    assert_eq!(Sdp::parse(DUP_TEXT).unwrap().duplicates().len(), 1);
    assert!(Sdp::parse(DUP_TEXT).unwrap().duplicates()[0].is_ok());
    hammer("SDP DUP", DUP_TEXT.as_bytes(), 0x5eed_0013, |bytes| {
        if let Ok(sdp) = Sdp::parse(&String::from_utf8_lossy(bytes)) {
            read_groups(&sdp);
        }
    });
}

const SECURE_TEXT: &str = "v=0\r\n\
    o=- 7 9 IN IP4 192.0.2.10\r\n\
    s=Studio A\r\n\
    c=IN IP4 239.69.1.2/32\r\n\
    t=0 0\r\n\
    m=audio 5004 RTP/SAVP 97\r\n\
    a=rtpmap:97 L24/48000/2\r\n\
    a=ptime:1\r\n\
    a=key-mgmt:mikey AQAFgBEiM0QBAA==\r\n\
    a=x-paradiso-sdp-auth:QUJD\r\n";

/// Reads what the description says of its protected streams, checking
/// that each maps back to a section and its key lines are slices of it.
fn read_protected(sdp: &Sdp) {
    let lines = sdp.attributes.len() + sdp.media.iter().map(|m| m.attributes.len()).sum::<usize>();
    for stream in sdp.protected_streams().iter().chain(&sdp.streams()) {
        assert!(sdp.media_of(stream).is_some());
        assert!(sdp.protocol_of(stream).is_some());
        let keys = sdp.key_mgmt(stream);
        assert!(keys.len() <= lines);
        for (id, data) in keys {
            assert!(!id.is_empty() && !data.is_empty());
        }
        let _ = sdp.attribute_of(stream, sdp::SDP_AUTH_ATTRIBUTE);
        // Written back, with the key line if it is one the writer takes.
        let mut out = String::new();
        let _ = stream.write_sdp_secure(&mut out, "QUJD", "QUJD");
    }
}

#[test]
fn sdp_protected_readers_never_panic_and_hold_no_more_than_their_length() {
    assert_eq!(
        Sdp::parse(SECURE_TEXT).unwrap().protected_streams().len(),
        1
    );
    hammer("SDP SAVP", SECURE_TEXT.as_bytes(), 0x5eed_0023, |bytes| {
        if let Ok(sdp) = Sdp::parse(&String::from_utf8_lossy(bytes)) {
            read_protected(&sdp);
        }
    });
}

#[test]
fn sdp_oversized_and_malformed_key_mgmt_lines() {
    let with = |lines: &str| SECURE_TEXT.replace("a=key-mgmt:mikey AQAFgBEiM0QBAA==\r\n", lines);
    // One line of a megabyte: read as it came, a slice of the text.
    let huge = format!("a=key-mgmt:mikey {}\r\n", "A".repeat(1 << 20));
    let text = with(&huge);
    let peak = peak_of(|| {
        let sdp = Sdp::parse(&text).unwrap();
        let stream = &sdp.protected_streams()[0];
        assert_eq!(sdp.key_mgmt(stream)[0].1.len(), 1 << 20);
    });
    assert!(peak <= allowed(text.len()), "held {peak}");
    // Malformed lines: no protocol id, no data, odd spacing, a colon.
    for lines in [
        "a=key-mgmt\r\n",
        "a=key-mgmt:\r\n",
        "a=key-mgmt:mikey\r\n",
        "a=key-mgmt: mikey\r\n",
        "a=key-mgmt:mikey \r\n",
        "a=key-mgmt:\u{0}\u{0} \u{0}\r\n",
        "a=key-mgmt:mikey ::::\r\n",
    ] {
        let sdp = Sdp::parse(&with(lines)).unwrap();
        assert!(sdp.streams().is_empty(), "{lines:?}");
        read_protected(&sdp);
    }
    // Many lines: as many pairs as lines, no more.
    let many = "a=key-mgmt:mikey QUJD\r\n".repeat(10_000);
    let sdp = Sdp::parse(&with(&many)).unwrap();
    let stream = &sdp.protected_streams()[0];
    assert_eq!(sdp.key_mgmt(stream).len(), 10_000);
}

#[test]
fn sdp_groups_over_their_bounds_are_left_out_holding_little() {
    let section =
        |mid: &str| format!("m=audio 5004 RTP/AVP 97\na=rtpmap:97 L24/48000/2\na=mid:{mid}\n");
    let long = "L".repeat(sdp::MAX_MID_LEN);
    let sections: String = (0..sdp::MAX_MEDIA)
        .map(|i| section(&format!("{}{i}", &long[..sdp::MAX_MID_LEN - 2])))
        .collect();
    // Sixteen sections with the longest mids, a group naming all of them
    // and one naming a seventeenth: the first is a group of 16 legs, the
    // second is over the bound.
    let all: String = (0..sdp::MAX_MEDIA)
        .map(|i| format!(" {}{i}", &long[..sdp::MAX_MID_LEN - 2]))
        .collect();
    let text = description(&format!("a=group:DUP{all}\n{sections}"));
    let sdp = Sdp::parse(&text).unwrap();
    assert_eq!(sdp.groups()[0].mids.len(), sdp::MAX_MEDIA);
    read_groups(&sdp);

    // 10,000 mids, in one line and in as many lines; and long tokens.
    let mids: String = (0..10_000).map(|i| format!(" m{i}")).collect();
    for lines in [
        format!("a=group:DUP{mids}\n"),
        (0..10_000)
            .map(|i| format!("a=group:DUP m{i} n{i}\n"))
            .collect(),
        format!("a=group:DUP {} b\n", "x".repeat(60_000)),
        format!("a=group:{} a b\n", "x".repeat(60_000)),
    ] {
        let text = description(&format!("{lines}{}", section("a")));
        let peak = peak_of(|| {
            let sdp = Sdp::parse(&text).unwrap();
            read_groups(&sdp);
            let _ = sdp.duplicates();
        });
        assert!(peak <= allowed(text.len()), "held {peak}");
    }
    let text = description(&format!("a=group:DUP{mids}\n{}", section("a")));
    let sdp = Sdp::parse(&text).unwrap();
    assert!(sdp.groups().is_empty());
    assert_eq!(sdp.duplicates(), [Err(sdp::DupError::GroupTooLarge)]);

    // Session-level mids, a mid on every section, and groups in sections.
    let text = format!(
        "v=0\no=- 1 1 IN IP4 192.0.2.1\ns=x\nc=IN IP4 239.69.0.1/32\na=mid:a\n\
         a=group:DUP a b\n{}a=group:DUP a b\n{}",
        section("a"),
        section("a")
    );
    let sdp = Sdp::parse(&text).unwrap();
    assert!(sdp.groups().len() == 1);
    assert_eq!(sdp.duplicates().len(), 1);
    assert!(sdp.duplicates()[0].is_err());
}

fn description(media: &str) -> String {
    format!("v=0\no=- 1 1 IN IP4 192.0.2.1\ns=x\nc=IN IP4 239.69.0.1/32\n{media}")
}

fn one_stream(media: &str) -> Option<sdp::StreamInfo> {
    let streams = Sdp::parse(&description(media)).ok()?.streams();
    assert!(streams.len() <= 1);
    streams.into_iter().next()
}

#[test]
fn sdp_values_at_and_past_their_limits() {
    let rate = |rtpmap: &str| {
        one_stream(&format!("m=audio 5004 RTP/AVP 97\na=rtpmap:97 {rtpmap}\n"))
            .map(|s| (s.sample_rate, s.channels, s.frames_per_packet))
    };
    assert_eq!(rate("L24/48000/2"), Some((48_000, 2, 48)));
    // A rate any receiver would size its buffers by: one past the largest
    // taken, or the largest the field holds, is no stream at all.
    let most = sdp::MAX_SAMPLE_RATE;
    assert_eq!(rate(&format!("L24/{most}/2")), Some((most, 2, most / 1000)));
    assert_eq!(rate(&format!("L24/{}/2", most + 1)), None);
    assert_eq!(rate("L24/4294967295/2"), None);
    assert_eq!(rate("L24/4294967296/2"), None);
    assert_eq!(rate("L24/0/2"), None);
    assert_eq!(rate("L24/48000/0"), None);
    // What a receiver's buffer would take is bounded: a second of the
    // stream, MAX_RING_BYTES (64 MiB) at most. So 256 channels at 48 kHz,
    // 32 at 384 kHz (RAVENNA's DXD rates, 352.8 and 384 kHz, are taken).
    assert_eq!(rate("L24/48000/256"), Some((48_000, 256, 48)));
    assert_eq!(rate("L24/48000/257"), None);
    assert_eq!(rate("L24/48000/65535"), None);
    assert_eq!(rate("L24/352800/2"), Some((352_800, 2, 352)));
    assert_eq!(rate("L24/384000/32"), Some((384_000, 32, 384)));
    assert_eq!(rate("L24/384000/33"), None);
    assert_eq!(rate("L24/48000/65536"), None);
    assert_eq!(rate("L24"), None);
    assert_eq!(rate("L24//"), None);

    // A packet time that is absurd, or more than a second, falls back to
    // 1 ms rather than size anything by it.
    for ptime in [
        "1e308",
        "-1",
        "NaN",
        "inf",
        "0",
        "1001",
        "4294967296",
        "",
        "0.0001",
    ] {
        let s = one_stream(&format!(
            "m=audio 5004 RTP/AVP 97\na=rtpmap:97 L24/48000/2\na=ptime:{ptime}\n"
        ))
        .unwrap();
        assert_eq!(s.frames_per_packet, 48, "ptime {ptime}");
    }
    let s = one_stream("m=audio 5004 RTP/AVP 97\na=rtpmap:97 L24/48000/2\na=ptime:1000\n").unwrap();
    assert_eq!(s.frames_per_packet, 48_000);

    // Numbers too large for their fields are refused or ignored, never
    // wrapped.
    assert!(Sdp::parse("v=0\no=- 18446744073709551616 1 IN IP4 192.0.2.1\n").is_err());
    assert!(one_stream("m=audio 65536 RTP/AVP 97\na=rtpmap:97 L24/48000/2\n").is_none());
    assert!(Sdp::parse(&description("m=audio 65536 RTP/AVP 97\n")).is_err());
    assert!(one_stream("m=audio 5004 RTP/AVP 256\na=rtpmap:256 L24/48000/2\n").is_none());
    let s = one_stream(
        "m=audio 5004 RTP/AVP 97\na=rtpmap:97 L24/48000/2\na=mediaclk:direct=99999999999\n",
    )
    .unwrap();
    assert_eq!(s.media_clock_offset, None);
    // Empty values everywhere.
    for line in [
        "v=",
        "o=",
        "s=",
        "c=",
        "m=",
        "a=",
        "a=:",
        "a=rtpmap:",
        "=",
        "i=",
    ] {
        let _ = Sdp::parse(&description(&format!("{line}\n")));
    }
}

#[test]
fn sdp_refuses_more_media_or_a_longer_name_than_it_holds() {
    let section = "m=audio 5004 RTP/AVP 97\na=rtpmap:97 L24/48000/2\n";
    let most = section.repeat(sdp::MAX_MEDIA);
    assert_eq!(
        Sdp::parse(&description(&most)).unwrap().streams().len(),
        sdp::MAX_MEDIA
    );
    let more = section.repeat(sdp::MAX_MEDIA + 1);
    assert!(Sdp::parse(&description(&more)).is_err());
    // A datagram's worth of sections is refused at once, holding little.
    let flood = section.repeat(65_000 / section.len());
    let text = description(&flood);
    let peak = peak_of(|| assert!(Sdp::parse(&text).is_err()));
    assert!(peak <= allowed(text.len()), "held {peak}");

    // The name is copied into every stream: it is held to a length.
    let named = |len: usize| {
        format!(
            "v=0\no=- 1 1 IN IP4 192.0.2.1\ns={}\nc=IN IP4 239.69.0.1/32\n{}",
            "n".repeat(len),
            section.repeat(sdp::MAX_MEDIA)
        )
    };
    let streams = Sdp::parse(&named(sdp::MAX_NAME_LEN)).unwrap().streams();
    assert_eq!(streams[0].name.len(), sdp::MAX_NAME_LEN);
    assert!(Sdp::parse(&named(sdp::MAX_NAME_LEN + 1)).is_err());
    let text = named(60_000);
    let peak = peak_of(|| assert!(Sdp::parse(&text).is_err()));
    assert!(peak <= allowed(text.len()), "held {peak}");
}

// PTP.

fn ptp_messages() -> Vec<Vec<u8>> {
    let source = PortIdentity {
        clock: ClockIdentity([0x00, 0x1d, 0xc1, 0xff, 0xfe, 0x12, 0x34, 0x56]),
        port: 1,
    };
    let header = |message_type| Header {
        message_type,
        domain: 0,
        flags: ptp::FLAG_TWO_STEP,
        correction: 0x1234 << 16,
        source,
        sequence_id: 7,
        log_interval: -3,
    };
    let now = 1_797_000_000_123_456_789i64;
    [
        (ptp::SYNC, Message::Sync { origin_ns: now }),
        (ptp::DELAY_REQ, Message::DelayReq { origin_ns: now }),
        (
            ptp::FOLLOW_UP,
            Message::FollowUp {
                precise_origin_ns: now,
            },
        ),
        (
            ptp::DELAY_RESP,
            Message::DelayResp {
                receive_ns: now,
                requesting: source,
            },
        ),
        (
            ptp::ANNOUNCE,
            Message::Announce(Announce {
                origin_ns: 0,
                utc_offset: 37,
                priority1: 128,
                clock_class: 248,
                clock_accuracy: 0xfe,
                variance: 0xffff,
                priority2: 128,
                grandmaster: source.clock,
                steps_removed: 0,
                time_source: 0xa0,
            }),
        ),
    ]
    .into_iter()
    .map(|(message_type, message)| ptp::write(&header(message_type), &message).unwrap())
    .collect()
}

#[test]
fn ptp_never_panics_and_refuses_what_its_length_does_not_hold() {
    for (index, valid) in ptp_messages().into_iter().enumerate() {
        ptp::parse(&valid).unwrap();
        // Every cut short of the whole message is refused.
        for cut in 0..valid.len() {
            assert!(
                ptp::parse(&valid[..cut]).is_err(),
                "message {index}, cut {cut}"
            );
        }
        hammer("PTP", &valid, 0x5eed_0100 + index as u64, |bytes| {
            let _ = ptp::parse(bytes);
        });
        // A stated length past what arrived, short of the header, or at
        // the most the field holds.
        for length in [0u16, 1, 33, valid.len() as u16 + 1, 0xffff] {
            let mut lying = valid.clone();
            lying[2..4].copy_from_slice(&length.to_be_bytes());
            assert_eq!(
                ptp::parse(&lying),
                Err(PtpError::Truncated),
                "length {length}"
            );
        }
        // A length that leaves out the body is refused too, whatever the
        // datagram holds after it.
        let mut headless = valid.clone();
        headless[2..4].copy_from_slice(&34u16.to_be_bytes());
        assert_eq!(ptp::parse(&headless), Err(PtpError::Truncated));
        // Every message type and version.
        for kind in 0..16u8 {
            let mut changed = valid.clone();
            changed[0] = (changed[0] & 0xf0) | kind;
            let _ = ptp::parse(&changed);
        }
        for version in 0..16u8 {
            let mut changed = valid.clone();
            changed[1] = version;
            let read = ptp::parse(&changed);
            if version != 2 {
                assert_eq!(read, Err(PtpError::UnsupportedVersion(version)));
            }
        }
    }
}

// RTSP.

const RTSP_RESPONSE: &[u8] = b"RTSP/1.0 200 OK\r\nCSeq: 1\r\n\
    Content-Type: application/sdp\r\nContent-Length: 31\r\n\r\n\
    v=0\r\no=- 1 1 IN IP4 192.0.2.1\r\n";

#[test]
fn rtsp_never_panics_and_reads_no_body_it_was_not_given() {
    let (response, used) = Response::parse(RTSP_RESPONSE).unwrap().unwrap();
    assert_eq!((response.status, used), (200, RTSP_RESPONSE.len()));
    hammer("RTSP", RTSP_RESPONSE, 0x5eed_0200, |bytes| {
        if let Ok(Some((response, used))) = Response::parse(bytes) {
            assert!(used <= bytes.len());
            assert!(response.body.len() <= bytes.len());
        }
    });
}

#[test]
fn rtsp_content_lengths_past_what_a_length_holds() {
    let with_length = |length: &str| {
        format!("RTSP/1.0 200 OK\r\nCSeq: 1\r\nContent-Length: {length}\r\n\r\nv=0\r\n")
    };
    // Regression: a length that overflowed `usize` when added to the
    // header's panicked (in a debug build; in a release build it wrapped).
    for length in [
        usize::MAX.to_string(),
        (usize::MAX - 10).to_string(),
        (usize::MAX - 50).to_string(),
    ] {
        assert_eq!(
            Response::parse(with_length(&length).as_bytes()),
            Err(RtspError::Malformed),
            "{length}"
        );
    }
    // A length larger than what came is waited for, not read past.
    assert_eq!(Response::parse(with_length("1000000").as_bytes()), Ok(None));
    for refused in ["-1", "18446744073709551616", "0x10", " ", "1 2"] {
        assert_eq!(
            Response::parse(with_length(refused).as_bytes()),
            Err(RtspError::Malformed),
            "{refused:?}"
        );
    }
    assert_eq!(
        Response::parse(b"RTSP/1.0 99999 OK\r\n\r\n"),
        Err(RtspError::Malformed)
    );
    assert_eq!(
        Response::parse(b"RTSP/1.0 200 OK\r\nno colon\r\n\r\n"),
        Err(RtspError::Malformed)
    );
    assert_eq!(
        Response::parse(b"RTSP/1.0 200 \xff\r\n\r\n"),
        Err(RtspError::Malformed)
    );
    assert_eq!(Response::parse(b""), Ok(None));
}

#[test]
fn many_valid_groups_over_sixteen_sections_hold_and_do_little() {
    // A short line per group, each naming two sections that decode, the
    // sections stating nothing of their own (so each stream is read from
    // the session's lines), and the longest name.
    let sections: String = (0..sdp::MAX_MEDIA)
        .map(|i| {
            format!(
                "m=audio {} RTP/AVP 97\na=rtpmap:97 L24/48000/2\nc=IN IP4 239.69.{i}.1/32\na=mid:m{i}\n",
                5004 + i
            )
        })
        .collect();
    let session_lines: String = (0..200).map(|i| format!("a=x-pad{i}:1\n")).collect();
    for groups in [5, 100, 3000] {
        let lines: String = (0..groups)
            .map(|i| format!("a=group:DUP m{} m{}\n", i % 16, (i + 1) % 16))
            .collect();
        let text = format!(
            "v=0\no=- 1 1 IN IP4 192.0.2.1\ns={}\n{session_lines}{lines}{sections}",
            "n".repeat(sdp::MAX_NAME_LEN)
        );
        let sdp = Sdp::parse(&text).unwrap();
        let (mut count, mut peak, mut total) = (0, 0, 0);
        peak = peak.max(peak_of(|| {
            total = total_of(|| count = sdp.duplicates().len());
        }));
        assert!(count <= sdp::MAX_MEDIA + 1, "{groups} groups gave {count}");
        assert!(peak <= allowed(text.len()), "{groups}: held {peak}");
        // Work: what it asks of the allocator in all is bounded too, and
        // does not grow with the number of groups.
        assert!(total <= allowed(text.len()), "{groups}: asked for {total}");
        read_groups(&sdp);
    }
}
