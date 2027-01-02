// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Sample rates, encodings, packet times and packet sizes other than
//! 48 kHz L24 1 ms, through real sockets on the loopback interface (or the
//! one `ANYWAY_STREAM_TEST_INTERFACE` names): what a sender sends is received
//! bit for bit, and what is refused is refused with a reason.

#[path = "../src/env_alias.rs"]
mod env_alias;

use std::net::Ipv4Addr;
use std::time::{Duration, Instant};

use anyway_stream::clock::{ClockModel, MediaClock};
use anyway_stream::net;
use anyway_stream::proto::pcm::Encoding;
use anyway_stream::proto::sdp::{RefClock, StreamInfo};
use anyway_stream::receive_session::{ReceiveOptions, ReceiveSession};
use anyway_stream::send_session::{self, PacketSource, SendConfig, SendSession, Tone};

/// As in `tests/sessions.rs`: the loopback interface if multicast works on
/// it, the one `ANYWAY_STREAM_TEST_INTERFACE` names, or none (skipped).
fn interface() -> Option<Ipv4Addr> {
    static CHOSEN: std::sync::OnceLock<Option<Ipv4Addr>> = std::sync::OnceLock::new();
    let chosen = *CHOSEN.get_or_init(|| {
        match env_alias::var("ANYWAY_STREAM_TEST_INTERFACE") {
            Ok(text) => match text.parse::<Ipv4Addr>() {
                Ok(address) => return Some(address),
                Err(_) => {
                    panic!("ANYWAY_STREAM_TEST_INTERFACE must be an IPv4 address, not {text:?}")
                }
            },
            Err(std::env::VarError::NotPresent) => {}
            Err(error) => panic!("ANYWAY_STREAM_TEST_INTERFACE: {error}"),
        }
        multicast_works_on(Ipv4Addr::LOCALHOST).then_some(Ipv4Addr::LOCALHOST)
    });
    if chosen.is_none() {
        eprintln!("skipped: set ANYWAY_STREAM_TEST_INTERFACE");
    }
    chosen
}

fn multicast_works_on(interface: Ipv4Addr) -> bool {
    let group = Ipv4Addr::new(239, 69, 240, 250);
    let Ok(listener) = net::open_receiver(group, 0, interface, true) else {
        return false;
    };
    let Ok(port) = listener.local_addr().map(|address| address.port()) else {
        return false;
    };
    let Ok(sender) = net::open_sender(interface, 1, 0) else {
        return false;
    };
    let until = Instant::now() + Duration::from_secs(1);
    let mut buf = [0u8; 16];
    while Instant::now() < until {
        if sender.send_to(b"probe", (group, port)).is_err() {
            return false;
        }
        if listener.recv(&mut buf).is_ok_and(|length| length == 5) {
            return true;
        }
    }
    false
}

fn stream(origin: Ipv4Addr, destination: Ipv4Addr) -> StreamInfo {
    StreamInfo {
        name: "rates test".to_string(),
        origin,
        session_id: 1,
        session_version: 1,
        destination,
        port: 5004,
        ttl: 32,
        payload_type: 97,
        encoding: Encoding::L24,
        sample_rate: 48_000,
        channels: 2,
        frames_per_packet: 48,
        ref_clock: RefClock::Local,
        media_clock_offset: Some(0),
        source: None,
    }
}

/// Waits until `done`, or 10 s: a deadline, not a sleep, so that a slow
/// machine only takes longer. Whether `done` came: a caller that needs it
/// asserts it, or (as [`loop_back`]) counts what did not come.
fn wait_for(mut done: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if done() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn stream_timed() -> ReceiveOptions {
    let mut options = ReceiveOptions::default();
    options.stream_clock = true;
    options
}

fn free_running() -> ClockModel {
    ClockModel::fixed(net::local_now_ns(), net::system_tai_ns())
}

/// A datagram longer than the receive buffer used to be cut to it (2,048
/// bytes) and, when what was left was whole frames, taken as a shorter
/// packet: the audio after the cut lost and the next packet's frames
/// misplaced. A datagram up to ST 2110-10's extended size (8,960 bytes,
/// clause 6.4) is now taken whole, and a longer one is refused, not cut.
#[test]
fn a_long_datagram_is_taken_whole_or_refused_never_cut() {
    let Some(interface) = interface() else { return };
    let group = Ipv4Addr::new(239, 69, 241, 1);
    let mut info = stream(interface, group);
    info.encoding = Encoding::L16;
    let receiver =
        ReceiveSession::start(interface, &info, None, stream_timed()).expect("the receiver starts");
    let socket = net::open_sender(interface, 1, 0).expect("a sender socket");
    let send = |sequence: u16, timestamp: u32, frames: usize| {
        let mut packet = vec![0u8; 12 + frames * 4];
        anyway_stream::proto::rtp::RtpHeader {
            marker: false,
            payload_type: 97,
            sequence,
            timestamp,
            ssrc: 0x1234_5678,
        }
        .write(&mut packet);
        for (i, sample) in packet[12..].as_chunks_mut::<2>().0.iter_mut().enumerate() {
            *sample = ((i % 30_000) as i16 + 1).to_be_bytes();
        }
        socket.send_to(&packet, (group, info.port)).expect("sent");
    };
    // 997 frames of L16 stereo: a 4,000-byte datagram.
    send(1, 10_000, 997);
    let mut reader = receiver.reader();
    wait_for(|| reader.head().is_some());
    assert_eq!(reader.head(), Some(10_000 + 997), "taken whole");
    let mut audio = vec![0f32; 2];
    reader.read(10_000 + 996, &mut audio);
    assert_eq!(audio[1], (996 * 2 + 1 + 1) as f32 / 32_768.0);
    // Past the extended size: refused, not cut and taken.
    send(2, 10_997, 2_300);
    wait_for(|| receiver.stats().rejected > 0);
    assert_eq!(reader.head(), Some(10_000 + 997), "not taken");
    assert_eq!(receiver.stats().rejected, 1);
}

/// A run of datagrams too long to take does not hold up the packet
/// after it (F-20 of the second security review). Windows reports each
/// as an error of the read (WSAEMSGSIZE) where Linux and macOS cut it
/// short; the receive thread used to take that error for a broken socket
/// and pause 50 ms, so 20 of them held the next packet up for 1 s. Each
/// is now refused at once. They are sent 1 ms apart, so that none is
/// lost to a full socket buffer where the system caps it low (Linux).
#[test]
fn a_run_of_long_datagrams_does_not_hold_up_the_next_packet() {
    let Some(interface) = interface() else { return };
    let group = Ipv4Addr::new(239, 69, 241, 2);
    let mut info = stream(interface, group);
    info.encoding = Encoding::L16;
    let receiver =
        ReceiveSession::start(interface, &info, None, stream_timed()).expect("the receiver starts");
    let socket = net::open_sender(interface, 1, 0).expect("a sender socket");
    let packet = |sequence: u16, timestamp: u32, frames: usize| {
        let mut packet = vec![0u8; 12 + frames * 4];
        anyway_stream::proto::rtp::RtpHeader {
            marker: false,
            payload_type: 97,
            sequence,
            timestamp,
            ssrc: 0x1234_5678,
        }
        .write(&mut packet);
        packet
    };
    socket
        .send_to(&packet(1, 10_000, 48), (group, info.port))
        .expect("sent");
    let reader = receiver.reader();
    wait_for(|| reader.head().is_some());
    assert_eq!(reader.head(), Some(10_048));
    // 20 past the extended size (9,212 bytes each), then one to take.
    let long = packet(2, 10_048, 2_300);
    for _ in 0..20 {
        socket.send_to(&long, (group, info.port)).expect("sent");
        std::thread::sleep(Duration::from_millis(1));
    }
    let sent = Instant::now();
    socket
        .send_to(&packet(3, 10_048, 48), (group, info.port))
        .expect("sent");
    wait_for(|| reader.head() == Some(10_096));
    let after = sent.elapsed();
    assert_eq!(
        reader.head(),
        Some(10_096),
        "the packet after them is taken"
    );
    assert_eq!(receiver.stats().rejected, 20);
    // About 1 s with the old pause (less the 20 ms or so the sends took).
    assert!(after < Duration::from_millis(500), "{after:?}");
}

/// The sample of channel `c` at frame `n` of a pattern that tells every
/// frame of every channel from all others, as an integer of the encoding.
/// For F32 the pattern is scaled so that it goes past full scale (to about
/// ±3.8), which a float stream carries bit for bit.
fn pattern(encoding: Encoding, n: u32, c: usize) -> i32 {
    ((n as u64 + c as u64 * spread(encoding)) % (2 * offset(encoding) as u64)) as i32
        - offset(encoding)
}

/// The pattern's half range: it runs from `-offset` to `offset - 1`.
fn offset(encoding: Encoding) -> i32 {
    match encoding {
        Encoding::L24 | Encoding::F32 | Encoding::Am824 => 4_000_000,
        Encoding::L20 => 500_000,
        _ => 30_000,
    }
}

/// How far apart the channels' patterns are.
fn spread(encoding: Encoding) -> u64 {
    match encoding {
        Encoding::L24 | Encoding::F32 | Encoding::Am824 => 1_000_003,
        Encoding::L20 => 100_003,
        _ => 1_009,
    }
}

/// Full scale of the encoding, as a divisor (for F32, 2^20: see
/// [`pattern`]).
fn scale(encoding: Encoding) -> f32 {
    match encoding {
        Encoding::L24 | Encoding::Am824 => 8_388_608.0,
        Encoding::L20 => 524_288.0,
        Encoding::F32 => 1_048_576.0,
        _ => 32_768.0,
    }
}

/// Fills each packet with [`pattern`] of its frame counter.
struct Pattern {
    encoding: Encoding,
    channels: usize,
    next: u32,
}

impl PacketSource for Pattern {
    fn fill(&mut self, frame: i64, _: &ClockModel, _: &MediaClock, samples: &mut [f32]) -> i64 {
        for frame_samples in samples.chunks_exact_mut(self.channels) {
            for (c, sample) in frame_samples.iter_mut().enumerate() {
                *sample = pattern(self.encoding, self.next, c) as f32 / scale(self.encoding);
            }
            self.next += 1;
        }
        frame
    }
}

/// One stream mode: rate, encoding, channels, packet time designator.
#[derive(Clone, Copy, Debug)]
struct Mode {
    rate: u32,
    encoding: Encoding,
    channels: u16,
    packet_us: u32,
}

/// Sends `mode` from a [`SendSession`] for `seconds`, receives it from
/// the description the sender announces (read back from its SDP), and
/// checks that nothing was lost and the last 100 ms received are the
/// pattern sent, bit for bit. Returns the sender's lateness, worst and
/// mean, in nanoseconds, and the packets sent.
fn loop_back(group: Ipv4Addr, mode: Mode, seconds: f64) -> (i64, i64, u64) {
    loop_back_checking(group, mode, seconds, |_| {})
}

/// [`loop_back`], with `check` then run on the receiving session.
fn loop_back_checking(
    group: Ipv4Addr,
    mode: Mode,
    seconds: f64,
    check: impl FnOnce(&ReceiveSession),
) -> (i64, i64, u64) {
    let interface = interface().expect("checked by the caller");
    let frames = send_session::frames_for_packet_time(mode.rate, mode.packet_us)
        .unwrap_or_else(|| panic!("{mode:?}: no packet time"));
    let mut config = SendConfig::new("rates test", mode.channels);
    config.destination = Some(group);
    config.sample_rate = mode.rate;
    config.encoding = mode.encoding;
    config.frames_per_packet = frames;
    let mut sender = SendSession::open(interface, config, None, free_running())
        .unwrap_or_else(|e| panic!("{mode:?}: {e}"));
    // As a receiver finds it: through the announced description.
    let described = anyway_stream::proto::sdp::Sdp::parse(&sender.stream().to_sdp())
        .expect("the SDP parses")
        .streams()
        .remove(0);
    assert_eq!(
        (
            described.sample_rate,
            described.encoding,
            described.channels,
            described.frames_per_packet
        ),
        (mode.rate, mode.encoding, mode.channels, frames),
        "{mode:?}: the description"
    );
    let receiver = ReceiveSession::start(interface, &described, None, stream_timed())
        .unwrap_or_else(|e| panic!("{mode:?}: {e}"));
    let mut source = Pattern {
        encoding: mode.encoding,
        channels: mode.channels as usize,
        next: 0,
    };
    let (mut worst, mut total, mut timed) = (0i64, 0i64, 0i64);
    let began = Instant::now();
    while began.elapsed().as_secs_f64() < seconds {
        let sent = sender.send_next(&mut source);
        if !sent.resynced {
            worst = worst.max(sent.late_ns);
            total += sent.late_ns;
            timed += 1;
        }
    }
    let sent = sender.sent();
    assert!(sent > 0, "{mode:?}: nothing sent");
    // Waited for with a generous deadline, not slept for: a slow machine
    // takes longer, and loopback may drop a packet under load.
    wait_for(|| receiver.counts().packets >= sent);
    let counts = receiver.counts();
    assert!(counts.packets > 0, "{mode:?}: nothing received");
    // One stream, continuous: no sequence or timestamp discontinuity, no
    // packet refused. Loss is allowed, and accounted for below.
    assert_eq!(
        (
            counts.rejected,
            counts.duplicates,
            counts.timestamp_jumps,
            counts.sequence_restarts,
            counts.ssrc_changes
        ),
        (0, 0, 0, 0, 0),
        "{mode:?}: {counts:?}"
    );
    // Whatever was received, bit for bit: the last 100 ms (or all of it,
    // if less came), each frame the pattern or, where a packet was lost,
    // silence, and no more silence than the packets counted lost.
    let channels = mode.channels as usize;
    let window = (mode.rate as usize / 10).min(counts.packets as usize * frames as usize);
    let mut reader = receiver.reader();
    let head = reader.head().expect("audio arrived");
    let mut audio = vec![0f32; window * channels];
    reader.read(head.wrapping_sub(window as u32), &mut audio);
    let offset = offset(mode.encoding);
    let (k, first) = audio
        .chunks_exact(channels)
        .enumerate()
        .find(|(_, frame)| frame[0] != 0.0)
        .expect("audio in the window");
    let n0 = ((first[0] * scale(mode.encoding)).round() as i64 + offset as i64 - k as i64) as u32;
    let mut silent = 0u64;
    for (i, frame) in audio.chunks_exact(channels).enumerate() {
        let want: Vec<f32> = (0..channels)
            .map(|c| pattern(mode.encoding, n0 + i as u32, c) as f32 / scale(mode.encoding))
            .collect();
        if frame == want.as_slice() {
            continue;
        }
        assert!(
            frame.iter().all(|s| *s == 0.0),
            "{mode:?}: frame {i} is {frame:?}, not {want:?}"
        );
        silent += 1;
    }
    assert!(
        silent <= counts.lost * u64::from(frames),
        "{mode:?}: {silent} frames silent, {} packets lost",
        counts.lost
    );
    check(&receiver);
    (worst, total / timed.max(1), sent)
}

/// AES67 7.1, 7.2.1 and Table 2 (with Annex G's stream modes): at each
/// rate, each encoding at each of the packet times the standard names, sent
/// and received bit for bit, at 1 and 2 channels and at the most channels
/// that fit 1,440 bytes (up to 8). 4 ms at 96 kHz fits one channel
/// (Table 2's note). L20 (RFC 3190, not AES67) too, by the same counting
/// (T-L20): its packets are sized by [`Encoding::payload_bytes`] (two
/// samples in five bytes).
fn every_packet_time_at(rate: u32, first_group: u8) {
    // L16 and L24 in 239.69.242.x as before; L20 in groups of its own
    // (239.69.247.x), so that no two tests running at once share one.
    let (mut group, mut l20_group) = (first_group, first_group);
    for encoding in [Encoding::L16, Encoding::L24, Encoding::L20] {
        for packet_us in [125, 250, 333, 1000, 4000] {
            let frames = send_session::frames_for_packet_time(rate, packet_us).unwrap() as usize;
            let most = most_channels(encoding, frames, 8);
            let mut counts = vec![1, 2, most];
            if encoding == Encoding::L20 {
                // Three channels too: 60 bits a frame, not whole bytes
                // (every packet time here is an even number of frames, so
                // a packet still is).
                counts.insert(2, 3);
            }
            counts.retain(|c| (1..=most).contains(c));
            counts.dedup();
            for channels in counts {
                let mode = Mode {
                    rate,
                    encoding,
                    channels,
                    packet_us,
                };
                let at = if encoding == Encoding::L20 {
                    l20_group = l20_group.wrapping_add(1);
                    Ipv4Addr::new(239, 69, 247, l20_group.wrapping_sub(1))
                } else {
                    group = group.wrapping_add(1);
                    Ipv4Addr::new(239, 69, 242, group.wrapping_sub(1))
                };
                loop_back(at, mode, 0.3);
            }
        }
    }
}

/// The most channels, up to `cap`, whose packets of `frames` frames fit
/// 1,440 bytes of audio.
fn most_channels(encoding: Encoding, frames: usize, cap: u16) -> u16 {
    (1..=cap)
        .take_while(|&c| encoding.payload_bytes(frames * c as usize) <= 1440)
        .last()
        .unwrap_or(0)
}

#[test]
fn streams_at_44_1_khz_are_sent_and_received_exact() {
    if interface().is_none() {
        return;
    }
    every_packet_time_at(44_100, 0);
}

#[test]
fn streams_at_48_khz_are_sent_and_received_exact() {
    if interface().is_none() {
        return;
    }
    every_packet_time_at(48_000, 40);
}

#[test]
fn streams_at_96_khz_are_sent_and_received_exact() {
    if interface().is_none() {
        return;
    }
    every_packet_time_at(96_000, 80);
}

/// The doubles of 44.1 and 48 kHz, and 192 kHz: not in AES67 or ST
/// 2110-30, sent by the same counting (each packet time's frames scaled
/// with the rate), as far as 1,440 bytes allows (4 ms does not fit one
/// channel at 176.4 or 192 kHz).
#[test]
fn streams_at_88_2_khz_are_sent_and_received_exact() {
    if interface().is_none() {
        return;
    }
    every_packet_time_at(88_200, 120);
}

#[test]
fn streams_at_176_4_and_192_khz_are_sent_and_received_exact() {
    if interface().is_none() {
        return;
    }
    every_packet_time_at(176_400, 160);
    every_packet_time_at(192_000, 200);
}

/// AES67 7.2.1 and Annex G.2.2: "1 millisecond" at 44.1 kHz is 48 frames
/// (about 1.088 ms), as at 48 kHz; each packet time designator is the
/// sample count of the 48 kHz packet, scaled with the rate's multiple.
/// The description states the packet time to within half a frame (8.1).
#[test]
fn packet_times_are_counted_in_frames_as_aes67_names_them() {
    use send_session::frames_for_packet_time as frames;
    for (rate, expected) in [
        (44_100, [6, 12, 16, 48, 192]),
        (48_000, [6, 12, 16, 48, 192]),
        (88_200, [12, 24, 32, 96, 384]),
        (96_000, [12, 24, 32, 96, 384]),
        (176_400, [24, 48, 64, 192, 768]),
        (192_000, [24, 48, 64, 192, 768]),
    ] {
        for (us, want) in [125, 250, 333, 1000, 4000].into_iter().zip(expected) {
            assert_eq!(frames(rate, us), Some(want), "{rate} Hz, {us} µs");
        }
    }
    assert_eq!(frames(32_000, 1000), None);
    assert_eq!(frames(48_000, 500), None);
}

/// What is not sent is refused when the stream is opened, saying why;
/// 48 kHz L24 at 1 ms keeps the refusals it had.
#[test]
fn formats_that_are_not_sent_are_refused_with_a_reason() {
    let Some(interface) = interface() else { return };
    let refused = |change: &dyn Fn(&mut SendConfig)| {
        let mut config = SendConfig::new("refused", 2);
        config.destination = Some(Ipv4Addr::new(239, 69, 243, 1));
        change(&mut config);
        match SendSession::open(interface, config, None, free_running()) {
            Ok(_) => panic!("accepted"),
            Err(error) => error.to_string(),
        }
    };
    assert!(refused(&|c| c.sample_rate = 32_000).contains("32000 Hz"));
    assert!(refused(&|c| c.sample_rate = 384_000).contains("384000 Hz"));
    // 4 frames at 48 kHz is under 125 µs; 400 is over 4 ms.
    assert!(refused(&|c| c.frames_per_packet = 4).contains("125 µs"));
    assert!(refused(&|c| c.frames_per_packet = 400).contains("4 ms"));
    // 96 kHz 1 ms L24: 6 channels is 1,728 bytes of audio.
    let text = refused(&|c| {
        c.sample_rate = 96_000;
        c.frames_per_packet = 96;
        c.channels = 6;
    });
    assert!(
        text.contains("1728 bytes") && text.contains("1440"),
        "{text}"
    );
    // 4 ms at 192 kHz: one channel of L16 is 1,536 bytes.
    let text = refused(&|c| {
        c.sample_rate = 192_000;
        c.encoding = Encoding::L16;
        c.frames_per_packet = 768;
        c.channels = 1;
    });
    assert!(text.contains("1536 bytes"), "{text}");
    // More than 8 channels: only in packets shorter than 1 ms, said so.
    for (rate, frames) in [(44_100, 48), (96_000, 96), (48_000, 192)] {
        let text = refused(&|c| {
            c.sample_rate = rate;
            c.encoding = Encoding::L16;
            c.frames_per_packet = frames;
            c.channels = 9;
        });
        assert!(
            text.contains("9 channels") && text.contains("shorter than 1 ms"),
            "{text}"
        );
    }
    // F32 at 48 kHz in 1 ms packets: 8 channels is 1,536 bytes; 7 fit.
    let text = refused(&|c| {
        c.encoding = Encoding::F32;
        c.channels = 8;
    });
    assert!(
        text.contains("8 channels of x.anyway-F32") && text.contains("1536 bytes"),
        "{text}"
    );
    // F32 at 96 kHz in 4 ms packets: one channel is 1,536 bytes.
    let text = refused(&|c| {
        c.encoding = Encoding::F32;
        c.sample_rate = 96_000;
        c.frames_per_packet = 384;
        c.channels = 1;
    });
    assert!(text.contains("1536 bytes"), "{text}");
    // L20 at 192 kHz in 4 ms packets: one channel is 1,920 bytes.
    let text = refused(&|c| {
        c.encoding = Encoding::L20;
        c.sample_rate = 192_000;
        c.frames_per_packet = 768;
        c.channels = 1;
    });
    assert!(text.contains("1920 bytes"), "{text}");
    // AM824 (ST 2110-31): whole AES3 signals, at 44.1, 48 or 96 kHz, in
    // 1 ms or 125 µs packets.
    let am824 = |rate: u32, channels: u16, frames: u32| {
        refused(&|c| {
            c.encoding = Encoding::Am824;
            c.sample_rate = rate;
            c.channels = channels;
            c.frames_per_packet = frames;
        })
    };
    let text = am824(192_000, 2, 24);
    assert!(
        text.contains("AM824") && text.contains("192000 Hz"),
        "{text}"
    );
    let text = am824(48_000, 3, 48);
    assert!(text.contains("AES3") && text.contains("3 is odd"), "{text}");
    let text = am824(48_000, 2, 12);
    assert!(
        text.contains("125 µs") && text.contains("not 12 frames"),
        "{text}"
    );
    // 48 kHz L24 at 1 ms: refused as before, word for word.
    for channels in [0, 9] {
        assert_eq!(
            refused(&|c| c.channels = channels),
            "channels must be 1 to 8 (the most a 1 ms L24 packet interoperates with)"
        );
    }
}

/// The payload type follows the encoding (97 for L16 and L24, 120 for L20,
/// 122 for F32) unless one is given, and one outside the dynamic range
/// (96 to 127, RFC 3551 6) is refused. The description says it.
#[test]
fn payload_types_follow_the_encoding_unless_given() {
    let Some(interface) = interface() else { return };
    let open = |encoding: Encoding, payload_type: Option<u8>| {
        let mut config = SendConfig::new("payload type", 2);
        config.destination = Some(Ipv4Addr::new(239, 69, 243, 2));
        config.encoding = encoding;
        config.payload_type = payload_type;
        SendSession::open(interface, config, None, free_running())
    };
    for (encoding, given, want) in [
        (Encoding::L24, None, 97),
        (Encoding::L16, None, 97),
        (Encoding::L20, None, 120),
        (Encoding::F32, None, 122),
        (Encoding::Am824, None, 121),
        (Encoding::L24, Some(96), 96),
        (Encoding::F32, Some(97), 97),
        (Encoding::L20, Some(127), 127),
    ] {
        let session = open(encoding, given).unwrap_or_else(|e| panic!("{encoding:?}: {e}"));
        assert_eq!(
            session.stream().payload_type,
            want,
            "{encoding:?} {given:?}"
        );
        let rtpmap = format!("a=rtpmap:{want} {}/48000/2\r\n", encoding.name());
        assert!(
            session.description().contains(&rtpmap),
            "{}",
            session.description()
        );
    }
    for pt in [0, 95, 128, 255] {
        let text = match open(Encoding::L24, Some(pt)) {
            Ok(_) => panic!("payload type {pt} accepted"),
            Err(error) => {
                assert!(matches!(error, send_session::SendError::PayloadType(p) if p == pt));
                error.to_string()
            }
        };
        assert!(
            text.contains(&format!("payload type {pt}")) && text.contains("96 to 127"),
            "{text}"
        );
    }
}

/// T-F3: Anyway Stream's 32-bit float (`x.anyway-F32`), sent and received bit
/// for bit, past full scale (the pattern reaches about ±3.8): at 48 kHz in
/// 1 ms packets with 7 channels (the most that fit 1,440 bytes) and in
/// 125 µs packets with 60, and at 96 and 192 kHz. In groups of its own
/// (239.69.248.x).
#[test]
fn float_streams_are_sent_and_received_exact() {
    if interface().is_none() {
        return;
    }
    for (n, (rate, packet_us, channels)) in [
        (48_000, 1000, 7),
        (48_000, 125, 60),
        (48_000, 1000, 1),
        (96_000, 1000, 3),
        (96_000, 125, 30),
        (192_000, 1000, 1),
        (192_000, 125, 15),
    ]
    .into_iter()
    .enumerate()
    {
        let mode = Mode {
            rate,
            encoding: Encoding::F32,
            channels,
            packet_us,
        };
        loop_back(Ipv4Addr::new(239, 69, 248, n as u8), mode, 0.3);
    }
}

/// T-AM824: SMPTE ST 2110-31, sent and received: at 48 kHz in 1 ms
/// packets with 6 subframes and in 125 µs packets with 60, and at 44.1
/// and 96 kHz. Once its signals play, the PCM is bit for bit (the
/// pattern's 24-bit values); every signal plays with no fallback, no
/// misaligned block and no parity, CRCC or frame error, and each
/// sequence's channel status is the sender's (professional, linear PCM,
/// the stream's rate, a good CRCC). In groups of its own (239.69.249.x).
#[test]
fn am824_streams_are_sent_and_received_exact() {
    use anyway_stream::am824::PairReason;
    if interface().is_none() {
        return;
    }
    for (n, (rate, packet_us, channels)) in [
        (48_000, 1000, 6),
        (48_000, 125, 60),
        (48_000, 1000, 2),
        (44_100, 1000, 6),
        (44_100, 125, 60),
        (96_000, 1000, 2),
        (96_000, 125, 30),
        // Levels AX, B, BX, C and CX with fewer than the most.
        (48_000, 1000, 4),
        (44_100, 1000, 2),
        (44_100, 1000, 4),
        (48_000, 125, 8),
        (44_100, 125, 8),
        (96_000, 125, 4),
        (48_000, 125, 32),
        (96_000, 125, 16),
    ]
    .into_iter()
    .enumerate()
    {
        let mode = Mode {
            rate,
            encoding: Encoding::Am824,
            channels,
            packet_us,
        };
        loop_back_checking(
            Ipv4Addr::new(239, 69, 249, n as u8),
            mode,
            0.3,
            |receiver| {
                let am824 = receiver.counts().am824.expect("AM824 counts");
                assert!(am824.blocks > 0, "{mode:?}: {am824:?}");
                assert_eq!(
                    (
                        am824.fallbacks,
                        am824.block_misaligned,
                        am824.frame_misaligned,
                        am824.parity_errors,
                        am824.crc_errors,
                        am824.muted_pairs
                    ),
                    (0, 0, 0, 0, 0, 0),
                    "{mode:?}: {am824:?}"
                );
                let status = receiver.status_reader().expect("AM824");
                assert_eq!(status.sequences(), channels as usize);
                for k in 0..status.sequences() {
                    let block = status.read(k).expect("a block");
                    assert!(block.valid(), "{mode:?}: sequence {k}: {block:?}");
                    assert!(block.status.professional() && !block.status.non_audio());
                    assert_eq!(block.status.sample_rate(), Some(rate), "{mode:?}");
                }
                for k in 0..status.pairs() {
                    assert_eq!(status.pair(k).reason, PairReason::Audio, "{mode:?}");
                }
                assert!(!status.is_retired());
            },
        );
    }
}

/// T-AM824's start: a receiver that joins at the worst phase (the second
/// packet of a block, so 144 frames at 1 ms before the next block start)
/// plays from fewer than two blocks and a packet after it joined, with
/// no fallback counted. Through the packetizer and the receiver, without
/// sockets, so that the phase is exact.
#[test]
fn an_am824_stream_plays_within_two_blocks_and_a_packet_of_joining() {
    use anyway_stream::proto::pcm::Encoding as E;
    use anyway_stream::receiver::{Receiver, ReceiverConfig};
    use anyway_stream::sender::Packetizer;
    for (rate, frames) in [
        (48_000, 48),
        (48_000, 6),
        (44_100, 48),
        (96_000, 96),
        (96_000, 12),
    ] {
        let mut receiver = Receiver::new(ReceiverConfig::new(121, E::Am824, 2, rate, 4096));
        let mut packetizer = Packetizer::new(121, E::Am824, 2, 0x51, 0);
        let audio = vec![0.5f32; frames * 2];
        let mut packet = Vec::new();
        // Joined at the second packet of a block.
        let joined = frames as i64;
        let mut first_heard = None;
        for p in 0..(4 * 192 / frames as i64) {
            let frame = joined + p * frames as i64;
            let _ = packetizer.packet_at(frame, frame as u32, &audio, &mut packet);
            receiver.push(&packet, p * 1_000_000, None).unwrap();
            let mut out = vec![0f32; frames * 2];
            receiver.reader().read(frame as u32, &mut out);
            if first_heard.is_none() && out.iter().all(|s| *s == 0.5) {
                first_heard = Some(frame);
            }
        }
        let muted = first_heard.expect("it plays") - joined;
        assert!(
            muted < 2 * 192 + frames as i64,
            "{rate} Hz, {frames}-frame packets: muted for {muted} frames"
        );
        let am824 = receiver.counts().am824.expect("AM824 counts");
        assert_eq!((am824.fallbacks, am824.muted_pairs), (0, 0), "{am824:?}");
    }
}

/// T-AM824 over a sender's restart (another SSRC, sequence and timestamp
/// offset): the receiver starts the AES3 reading afresh, and counts no
/// misaligned block, no fallback and no parity or CRCC error.
#[test]
fn an_am824_sender_restart_misaligns_no_block() {
    let Some(interface) = interface() else { return };
    let group = Ipv4Addr::new(239, 69, 249, 20);
    let open = || {
        let mut config = SendConfig::new("am824 restart", 2);
        config.destination = Some(group);
        config.encoding = Encoding::Am824;
        SendSession::open(interface, config, None, free_running()).expect("sent")
    };
    let mut sender = open();
    let described = anyway_stream::proto::sdp::Sdp::parse(&sender.stream().to_sdp())
        .expect("the SDP parses")
        .streams()
        .remove(0);
    let receiver = ReceiveSession::start(interface, &described, None, stream_timed()).unwrap();
    let mut source = Pattern {
        encoding: Encoding::Am824,
        channels: 2,
        next: 0,
    };
    let mut sent = 0;
    for _ in 0..2 {
        let began = Instant::now();
        while began.elapsed() < Duration::from_millis(300) {
            sender.send_next(&mut source);
        }
        sent += sender.sent();
        // A new sender's first packets are another's to the receiver
        // until it follows it: counted apart, not in `packets`.
        wait_for(|| {
            let counts = receiver.counts();
            counts.packets + counts.other_senders >= sent
        });
        sender = open();
    }
    let counts = receiver.counts();
    assert!(counts.ssrc_changes >= 1, "{counts:?}");
    let am824 = counts.am824.expect("AM824 counts");
    assert!(am824.blocks > 0, "{am824:?}");
    assert_eq!(
        (
            am824.block_misaligned,
            am824.fallbacks,
            am824.parity_errors,
            am824.crc_errors,
            am824.muted_pairs
        ),
        (0, 0, 0, 0, 0),
        "{am824:?}"
    );
    // Its AES3 state is no longer written once the session stops.
    let status = receiver.status_reader().expect("AM824");
    assert!(!status.is_retired());
    drop(receiver);
    assert!(status.is_retired());
}

/// The values T-F3 sends on its seven channels, the same in every frame,
/// and what each must arrive as.
const SENT: [f32; 7] = [
    3.0e38,                  // far past full scale
    -0.0,                    // kept, sign and all
    f32::MIN_POSITIVE,       // the smallest normal value
    1.0 / 8_388_608.0 / 7.0, // the L24 step / 7: no 24-bit value
    f32::NAN,                // non-finite: +0.0, counted
    f32::INFINITY,           // non-finite: +0.0, counted
    -1.0e-40,                // subnormal: -0.0, counted
];

fn arrived() -> [u32; 7] {
    [
        3.0e38f32.to_bits(),
        0x8000_0000,
        f32::MIN_POSITIVE.to_bits(),
        (1.0f32 / 8_388_608.0 / 7.0).to_bits(),
        0,
        0,
        0x8000_0000,
    ]
}

/// Counts its fills: each is one packet encoded, whether or not it left.
struct Specials(u64);

impl PacketSource for Specials {
    fn fill(&mut self, frame: i64, _: &ClockModel, _: &MediaClock, samples: &mut [f32]) -> i64 {
        self.0 += 1;
        for frame_samples in samples.as_chunks_mut::<{ SENT.len() }>().0 {
            *frame_samples = SENT;
        }
        frame
    }
}

/// T-F3's special values: kept bit for bit into the receiver's ring, or
/// arriving as zero of the right kind and counted at both ends (the
/// sender's [`anyway_stream::send_session::SendCounts`], also through its
/// reader, and the receiver's `ReceiveCounts`).
#[test]
fn float_values_arrive_bit_for_bit_and_the_rest_as_zero_counted_at_both_ends() {
    let Some(interface) = interface() else { return };
    let mut config = SendConfig::new("float values", SENT.len() as u16);
    config.destination = Some(Ipv4Addr::new(239, 69, 248, 100));
    config.encoding = Encoding::F32;
    let mut sender = SendSession::open(interface, config, None, free_running()).unwrap();
    assert_eq!(sender.stream().payload_type, 122);
    let described = anyway_stream::proto::sdp::Sdp::parse(&sender.stream().to_sdp())
        .unwrap()
        .streams()
        .remove(0);
    assert_eq!(described.encoding, Encoding::F32);
    let receiver = ReceiveSession::start(interface, &described, None, stream_timed()).unwrap();
    let send_counts = sender.counts_reader();
    let mut specials = Specials(0);
    let began = Instant::now();
    while began.elapsed() < Duration::from_millis(300) {
        sender.send_next(&mut specials);
    }
    let sent = sender.sent();
    wait_for(|| receiver.counts().packets >= sent);
    let frames = u64::from(sender.stream().frames_per_packet);

    // The sender: two non-finite and one subnormal sample a frame, in
    // every packet encoded (counted whether or not it then left: a packet
    // held for a sleep is encoded and not sent).
    let at_send = send_counts.read();
    assert_eq!(at_send, sender.counts());
    assert_eq!(at_send.packets, sent);
    assert!(specials.0 >= sent);
    assert_eq!(at_send.non_finite, 2 * frames * specials.0, "{at_send:?}");
    assert_eq!(at_send.subnormal, frames * specials.0, "{at_send:?}");

    // The receiver: the sender already wrote zeros, so nothing arrives
    // to be replaced: counted at the sending end only.
    let counts = receiver.counts();
    assert_eq!((counts.non_finite, counts.subnormal), (0, 0), "{counts:?}");
    assert_eq!(counts.rejected, 0);

    // The ring, bit for bit: every frame received is `arrived()`; a frame
    // of a packet lost is silence (+0.0), and only as many as were lost.
    let mut reader = receiver.reader();
    let head = reader.head().expect("audio arrived");
    let window = 4_800usize.min(counts.packets as usize * frames as usize);
    let mut audio = vec![9f32; window * SENT.len()];
    reader.read(head.wrapping_sub(window as u32), &mut audio);
    let mut silent = 0u64;
    for frame in audio.as_chunks::<{ SENT.len() }>().0 {
        let bits: Vec<u32> = frame.iter().map(|s| s.to_bits()).collect();
        if bits == arrived() {
            continue;
        }
        assert!(bits.iter().all(|b| *b == 0), "{bits:08x?}");
        silent += 1;
    }
    assert!(silent <= counts.lost * frames, "{silent} silent frames");
}

/// A receiver counts the non-finite and subnormal samples another sender
/// writes raw (this one, hand-made, writes them unchanged), and stores
/// them as zeros.
#[test]
fn a_receiver_counts_raw_non_finite_and_subnormal_samples() {
    let Some(interface) = interface() else { return };
    let group = Ipv4Addr::new(239, 69, 248, 101);
    let mut info = stream(interface, group);
    (info.encoding, info.payload_type, info.channels) = (Encoding::F32, 122, 2);
    let receiver = ReceiveSession::start(interface, &info, None, stream_timed()).unwrap();
    let socket = net::open_sender(interface, 1, 0).unwrap();
    let mut packetizer = anyway_stream::sender::Packetizer::new(122, Encoding::F32, 2, 5, 1);
    let mut packet = Vec::new();
    for n in 0..20u32 {
        packetizer.packet(n * 48, &[0.5; 96], &mut packet);
        // Frame 0: a signalling NaN on the left, the largest subnormal
        // (negative) on the right.
        packet[12..16].copy_from_slice(&0x7fa0_0000u32.to_be_bytes());
        packet[16..20].copy_from_slice(&0x807f_ffffu32.to_be_bytes());
        socket.send_to(&packet, (group, info.port)).unwrap();
        std::thread::sleep(Duration::from_millis(1));
    }
    wait_for(|| receiver.counts().packets >= 20);
    let counts = receiver.counts();
    assert_eq!(
        (counts.packets, counts.non_finite, counts.subnormal),
        (20, 20, 20),
        "{counts:?}"
    );
    let mut reader = receiver.reader();
    let mut frame = [9f32; 2];
    reader.read(19 * 48, &mut frame);
    assert_eq!(frame.map(f32::to_bits), [0, 0x8000_0000]);
}

/// ST 2110-30 clause 7, Table 3: a receiver of level C takes 48 kHz in
/// 125 µs packets at 1 to 64 channels, of level CX also 96 kHz at 125 µs
/// at 1 to 32 (levels B and BX are the same up to 8). And Table 2: a sender
/// of level C or CX sends 9 to 64 or 9 to 32. Sent from a [`SendSession`]
/// and received bit for bit, in L24 (and L16 at the widest).
#[test]
fn level_c_and_cx_streams_of_up_to_64_and_32_channels_are_exact() {
    if interface().is_none() {
        return;
    }
    let mut group = 0;
    for (rate, counts) in [(48_000, [1, 8, 9, 32, 64]), (96_000, [1, 8, 9, 16, 32])] {
        for channels in counts {
            let mode = Mode {
                rate,
                encoding: Encoding::L24,
                channels,
                packet_us: 125,
            };
            loop_back(Ipv4Addr::new(239, 69, 244, group), mode, 0.3);
            group += 1;
        }
        let widest = Mode {
            rate,
            encoding: Encoding::L16,
            channels: counts[4],
            packet_us: 125,
        };
        loop_back(Ipv4Addr::new(239, 69, 244, group), widest, 0.3);
        group += 1;
    }
}

/// SMPTE ST 2110-30 clause 7, Table 3: a receiver of a level supports
/// every combination of rate, packet time and channel count in its rows.
/// The rows of all six levels together are 48 kHz at 1 ms (1 to 8
/// channels), 96 kHz at 1 ms (1 to 4), 48 kHz at 125 µs (1 to 64) and
/// 96 kHz at 125 µs (1 to 32): each of these 108 combinations is sent
/// from a [`SendSession`] (so Table 2's sender points are among them) and
/// received bit for bit, in L24 and in L16 (216 in all), four at a time.
/// L16 as well because AES67-2023 7.1 (Annex G.4, R1 and R4), which ST
/// 2110-30 clause 6.2.1 makes binding, asks receivers for both encodings
/// at every count. On loopback, timed from the stream's packets.
#[test]
fn every_combination_of_table_3_is_received_exact() {
    if interface().is_none() {
        return;
    }
    // (rate, packet time, most channels), each row of Table 3 once.
    let rows = [
        (48_000, 1000, 8),
        (96_000, 1000, 4),
        (48_000, 125, 64),
        (96_000, 125, 32),
    ];
    let modes: Vec<Mode> = [Encoding::L24, Encoding::L16]
        .into_iter()
        .flat_map(|encoding| {
            rows.iter().flat_map(move |&(rate, packet_us, most)| {
                (1..=most).map(move |channels| Mode {
                    rate,
                    encoding,
                    channels,
                    packet_us,
                })
            })
        })
        .collect();
    assert_eq!(modes.len(), 2 * (8 + 4 + 64 + 32));
    // Every packet sent is received: none lost. Loopback drops a packet
    // only when the machine is starved (a socket buffer overrun), not for
    // anything the stream does, so a combination that lost any is sent
    // once more, and must lose none then; what the first try lost is
    // printed.
    let lost_on_a_try = |group: Ipv4Addr, mode: Mode| {
        let mut received = 0;
        let (_, _, sent) = loop_back_checking(group, mode, 0.2, |receiver| {
            received = receiver.counts().packets;
        });
        sent.saturating_sub(received)
    };
    // L24 in 239.69.230.x, L16 in 239.69.233.x: a group for each.
    let group_of = |n: usize| {
        let (octet, k) = if n < 108 { (230, n) } else { (233, n - 108) };
        Ipv4Addr::new(239, 69, octet, k as u8)
    };
    for (chunk, modes) in modes.chunks(4).enumerate() {
        std::thread::scope(|scope| {
            for (i, &mode) in modes.iter().enumerate() {
                let group = group_of(chunk * 4 + i);
                scope.spawn(move || {
                    let lost = lost_on_a_try(group, mode);
                    if lost > 0 {
                        println!("measured: {mode:?}: {lost} lost on the first try");
                        let lost = lost_on_a_try(group, mode);
                        assert_eq!(lost, 0, "{mode:?}: packets lost on two tries");
                    }
                });
            }
        });
    }
}

/// The packets of a stream as they leave, off a socket of the test's own.
fn captured(mut config: SendConfig, wanted: usize) -> Vec<Vec<u8>> {
    let interface = interface().expect("checked by the caller");
    let group = config.destination.expect("given");
    let (encoding, channels) = (config.encoding, usize::from(config.channels));
    // A port of its own: a socket on one port hears every group joined on
    // it, those of the other tests too.
    config.port = 40_000 + u16::from(group.octets()[3]);
    let mut sender = SendSession::open(interface, config, None, free_running()).expect("sent");
    let socket = net::open_receiver(group, sender.stream().port, interface, false).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_millis(500)))
        .unwrap();
    let mut source = Pattern {
        encoding,
        channels,
        next: 0,
    };
    let (mut heard, mut buf) = (Vec::new(), [0u8; 2048]);
    while heard.len() < wanted {
        while sender.send_next(&mut source).resynced {}
        let n = socket.recv(&mut buf).expect("a packet a send");
        heard.push(buf[..n].to_vec());
    }
    heard
}

/// SMPTE ST 2110-31 5.3 and 5.5: an AM824 stream's marker bit is 0, and its
/// timestamps are the frames of the reference clock with no offset, a
/// packet's frames apart: each is the frame its block phase is taken from.
#[test]
fn am824_packets_have_no_marker_and_timestamps_of_the_reference_clock() {
    use anyway_stream::proto::am824::Subframe;
    use anyway_stream::proto::rtp::RtpPacket;
    if interface().is_none() {
        return;
    }
    for (n, (rate, frames)) in [(48_000, 48), (48_000, 6), (44_100, 48), (96_000, 12)]
        .into_iter()
        .enumerate()
    {
        let mut config = SendConfig::new("am824 header", 2);
        config.destination = Some(Ipv4Addr::new(239, 69, 249, 30 + n as u8));
        config.encoding = Encoding::Am824;
        config.sample_rate = rate;
        config.frames_per_packet = frames;
        let clock = MediaClock {
            sample_rate: rate,
            offset: 0,
        };
        let packets = captured(config, 100);
        let now = clock.frame(net::system_tai_ns()) as u32;
        let mut last: Option<u32> = None;
        let mut starts = 0;
        for bytes in &packets {
            assert_eq!(bytes[1] & 0x80, 0, "the marker bit");
            let packet = RtpPacket::parse(bytes).unwrap();
            let timestamp = packet.header.timestamp;
            // The last left a moment ago, the first at most 10 s.
            assert!(
                now.wrapping_sub(timestamp) < 10 * rate,
                "{timestamp} at {now}"
            );
            if let Some(last) = last.replace(timestamp) {
                assert_eq!(timestamp.wrapping_sub(last) % frames, 0);
            }
            // The media frame is counted in 64 bits, the timestamp is its
            // low 32 (2^32 is no multiple of 192): the phase by the frame.
            let frame = clock.frame(net::system_tai_ns());
            let frame = frame - i64::from((frame as u32).wrapping_sub(timestamp));
            for (k, word) in packet.payload.as_chunks::<4>().0.iter().enumerate() {
                let at_start = (frame + (k / 2) as i64) % 192 == 0 && k % 2 == 0;
                let subframe = Subframe::from_bytes(*word);
                assert_eq!(subframe.block_start, at_start, "{rate} Hz, frame {frame}");
                starts += usize::from(at_start);
            }
        }
        assert!(starts > 0);
    }
}

/// ST 2110-31 6.2: a channel order by ST 2110-30 is said for AM824 as for
/// L24, and read back.
#[test]
fn a_channel_order_is_said_with_am824() {
    use anyway_stream::proto::fmtp::ChannelOrder;
    let Some(interface) = interface() else { return };
    let mut config = SendConfig::new("am824 order", 2);
    config.destination = Some(Ipv4Addr::new(239, 69, 249, 40));
    config.encoding = Encoding::Am824;
    config.format_parameters.channel_order = Some(ChannelOrder::parse("ST").unwrap());
    let sender = SendSession::open(interface, config, None, free_running()).unwrap();
    let text = sender.description();
    assert!(text.contains("channel-order=SMPTE2110.(ST)"), "{text}");
    assert!(text.contains(" AM824/48000/2"), "{text}");
}

/// ST 2110-31 6.2: the group AES3 is said of an AM824 stream, and refused of
/// any other, as ST 2110-30 has no such symbol.
#[test]
fn the_aes3_group_is_for_am824_alone() {
    use anyway_stream::proto::fmtp::ChannelOrder;
    let Some(interface) = interface() else { return };
    for encoding in [Encoding::Am824, Encoding::L24, Encoding::L16] {
        let mut config = SendConfig::new("aes3 order", 4);
        config.destination = Some(Ipv4Addr::new(239, 69, 249, 41));
        config.encoding = encoding;
        config.format_parameters.channel_order = Some(ChannelOrder::parse("ST,AES3").unwrap());
        match SendSession::open(interface, config, None, free_running()) {
            Ok(sender) => {
                assert_eq!(encoding, Encoding::Am824);
                let text = sender.description();
                assert!(text.contains("channel-order=SMPTE2110.(ST,AES3)"), "{text}");
            }
            Err(error) => {
                assert_ne!(encoding, Encoding::Am824, "{error}");
                assert!(
                    error.to_string().contains("only an AM824 stream"),
                    "{error}"
                );
            }
        }
    }
}

/// Packets of `lengths` frames taken in turn, made by the packetizer and
/// given to the receiver in `order` (by packet): what it plays is the
/// pattern, bit for bit, but the first `muted` frames.
fn pushed(
    encoding: Encoding,
    (rate, channels): (u32, usize),
    lengths: &[usize],
    order: &[usize],
    muted: usize,
) {
    use anyway_stream::receiver::{Receiver, ReceiverConfig};
    use anyway_stream::sender::Packetizer;
    let mut receiver = Receiver::new(ReceiverConfig::new(97, encoding, channels, rate, 16_384));
    let mut packetizer = Packetizer::new(97, encoding, channels, 0x51, 0);
    let (mut frame, mut packets) = (0usize, Vec::new());
    let value =
        |frame: usize, c: usize| pattern(encoding, frame as u32, c) as f32 / scale(encoding);
    for n in 0..order.len() {
        let frames = lengths[n % lengths.len()];
        let audio: Vec<f32> = (0..frames * channels)
            .map(|k| value(frame + k / channels, k % channels))
            .collect();
        let mut packet = Vec::new();
        let _ = packetizer.packet_at(frame as i64, frame as u32, &audio, &mut packet);
        packets.push(packet);
        frame += frames;
    }
    for (at, &n) in order.iter().enumerate() {
        receiver
            .push(&packets[n], at as i64 * 125_000, None)
            .unwrap_or_else(|e| panic!("{encoding:?} packet {n}: {e:?}"));
    }
    let counts = receiver.counts();
    assert_eq!(
        (counts.lost, counts.rejected, counts.too_late),
        (0, 0, 0),
        "{counts:?}"
    );
    let mut audio = vec![0f32; frame * channels];
    receiver.reader().read(0, &mut audio);
    for (at, samples) in audio.chunks_exact(channels).enumerate().skip(muted) {
        for (c, sample) in samples.iter().enumerate() {
            assert_eq!(*sample, value(at, c), "{encoding:?} frame {at} channel {c}");
        }
    }
}

/// AES67-2023 7.2 (PICS 7.2.0-2 and 7.2.0-3): a receiver is told no packet
/// time; the length of each packet may be another, and the audio is whole.
#[test]
fn a_change_of_packet_time_in_a_stream_loses_nothing() {
    let order: Vec<usize> = (0..60).collect();
    for lengths in [&[48, 6][..], &[6, 12, 48, 16, 192]] {
        pushed(Encoding::L24, (48_000, 2), lengths, &order, 0);
        pushed(Encoding::L16, (48_000, 2), lengths, &order, 0);
    }
}

/// Whether the last `window` frames received are [`Pattern`]'s in L24 and two
/// channels, bit for bit, but for at most `skipped` silent ones: a sender
/// whose thread did not get to run for more than 100 ms goes on from the
/// present, and gives up the packets between with their sequence numbers
/// ([`SendSession::stalled_packets`]). They count as lost and none was: on a
/// Windows machine with every processor busy 116 to 373 of 500 packets went
/// so, and each of them was received.
fn last_audio_is_the_pattern(receiver: &ReceiveSession, window: usize, skipped: u64) {
    let full = scale(Encoding::L24);
    let mut reader = receiver.reader();
    let head = reader.head().expect("audio arrived");
    let mut audio = vec![0f32; 2 * window];
    reader.read(head.wrapping_sub(window as u32), &mut audio);
    // The pattern goes on after a gap where it was before it.
    let mut next: Option<u32> = None;
    let mut silent = 0;
    for (at, frame) in audio.as_chunks::<2>().0.iter().enumerate() {
        if *frame == [0.0, 0.0] {
            silent += 1;
            continue;
        }
        let n = next.unwrap_or_else(|| {
            let first = (frame[0] * full).round() as i64;
            (first + i64::from(offset(Encoding::L24))) as u32
        });
        let want = |c| pattern(Encoding::L24, n, c) as f32 / full;
        assert_eq!(*frame, [want(0), want(1)], "frame {at}");
        next = Some(n + 1);
    }
    assert!(
        silent <= skipped,
        "{silent} frames silent, {skipped} skipped"
    );
}

/// The same through a session: a description that says 1 ms, or 125 µs, of
/// a stream sent at the other, or says none (read as 1 ms).
#[test]
fn a_wrong_packet_time_in_the_description_loses_nothing() {
    let Some(interface) = interface() else { return };
    for (n, (sent_frames, said)) in [(6, 48), (48, 6)].into_iter().enumerate() {
        let mut config = SendConfig::new("wrong ptime", 2);
        config.destination = Some(Ipv4Addr::new(239, 69, 249, 50 + n as u8));
        config.frames_per_packet = sent_frames;
        let mut sender = SendSession::open(interface, config, None, free_running()).unwrap();
        let mut info = sender.stream().clone();
        info.frames_per_packet = said;
        let receiver = ReceiveSession::start(interface, &info, None, stream_timed()).unwrap();
        let mut source = Pattern {
            encoding: Encoding::L24,
            channels: 2,
            next: 0,
        };
        let began = Instant::now();
        while began.elapsed() < Duration::from_millis(300) {
            sender.send_next(&mut source);
        }
        assert!(wait_for(|| receiver.counts().packets >= sender.sent()));
        let counts = receiver.counts();
        assert_eq!(
            (counts.lost, counts.rejected, counts.timestamp_jumps),
            (sender.stalled_packets(), 0, 0),
            "{counts:?}"
        );
        last_audio_is_the_pattern(&receiver, 4_800, counts.lost * u64::from(sent_frames));
    }
}

/// ST 2110-31 5.6 (AES67 7.5): AM824 packets up to 19 packet times out of
/// their order are all placed, as PCM's are, once the stream plays (it is
/// silent until a block of channel status in order says it is PCM).
#[test]
fn am824_packets_out_of_place_are_all_placed() {
    // Three blocks of channel status in order.
    let mut order: Vec<usize> = (0..96).collect();
    for block in 0..20 {
        order.extend((96 + block * 20..96 + (block + 1) * 20).rev());
    }
    for (rate, frames) in [(48_000, 6), (44_100, 6), (96_000, 12)] {
        pushed(
            Encoding::Am824,
            (rate, 8),
            &[frames],
            &order,
            2 * 192 + frames,
        );
    }
}

/// ST 2110-31 clause 7, levels D and DX: 80 µs packets (90 µs at 44.1 kHz)
/// of 80 subframes, 40 at 96 kHz, are received.
#[test]
fn am824_at_80_us_with_the_most_channels_is_received() {
    let order: Vec<usize> = (0..400).collect();
    for (rate, frames, channels) in [(48_000, 4, 80), (44_100, 4, 80), (96_000, 8, 40)] {
        pushed(
            Encoding::Am824,
            (rate, channels),
            &[frames],
            &order,
            2 * 192 + frames,
        );
    }
}

/// A tone sent to `239.69.249.last`, with a socket that hears its packets.
fn heard_sender(interface: Ipv4Addr, last: u8, port: u16) -> (SendSession, std::net::UdpSocket) {
    let mut config = SendConfig::new("heard", 2);
    config.destination = Some(Ipv4Addr::new(239, 69, 249, last));
    config.port = port;
    let sender = SendSession::open(interface, config, None, free_running()).unwrap();
    let to = sender.stream().destination;
    let listener = net::open_receiver(to, port, interface, false).unwrap();
    listener
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    (sender, listener)
}

/// AES67-2023 6.2 (6.2-11): a receiver does not depend on the marking it
/// sees. Every packet of a stream is passed on to another group with the
/// next of six markings, and all are received.
#[test]
fn a_stream_is_received_however_its_packets_are_marked() {
    let Some(interface) = interface() else { return };
    let (mut sender, listener) = heard_sender(interface, 63, 40_180);
    let mut info = sender.stream().clone();
    info.destination = Ipv4Addr::new(239, 69, 249, 64);
    let receiver = ReceiveSession::start(interface, &info, None, stream_timed()).unwrap();
    // Best effort, a low class, the media's, the clock's, and two others.
    let marked = [0, 8, 34, 46, 18, 56].map(|dscp| {
        let (socket, warning) = net::open_sender_reporting(interface, 1, dscp).unwrap();
        assert_eq!(warning, None, "marked {dscp}");
        socket
    });
    let mut tone = Tone::new(1000.0, -20.0, 48_000, 2);
    let (mut packet, mut passed) = ([0u8; 2048], 0u64);
    while passed < 1_200 {
        if sender.send_next(&mut tone).resynced {
            continue;
        }
        let length = listener.recv(&mut packet).unwrap();
        marked[passed as usize % marked.len()]
            .send_to(&packet[..length], (info.destination, info.port))
            .unwrap();
        passed += 1;
    }
    assert!(wait_for(|| receiver.counts().packets >= passed));
    let counts = receiver.counts();
    assert_eq!(counts.packets, passed, "{counts:?}");
    assert_eq!(counts.lost, sender.stalled_packets(), "{counts:?}");
}

/// AES67-2023 7.2.0 (7.2.0-1): a sender keeps its packet time for as long
/// as its session lasts, also when it is described anew.
#[test]
fn a_sender_keeps_its_packet_time_through_a_session() {
    let Some(interface) = interface() else { return };
    let (mut sender, listener) = heard_sender(interface, 65, 40_190);
    let mut tone = Tone::new(1000.0, -20.0, 48_000, 2);
    let (mut packet, mut last) = ([0u8; 2048], None);
    let (mut read, mut described) = (0, false);
    while read < 1_500 {
        if read == 700 && !described {
            described = sender.describe("heard anew", Vec::new()).unwrap();
            assert!(described);
        }
        if sender.send_next(&mut tone).resynced {
            continue;
        }
        let length = listener.recv(&mut packet).unwrap();
        // 48 frames of two channels of 3 bytes, 1 ms, in every packet.
        assert_eq!(length, 12 + 48 * 2 * 3, "packet {read}");
        let timestamp = u32::from_be_bytes(packet[4..8].try_into().unwrap());
        let sequence = u16::from_be_bytes([packet[2], packet[3]]);
        if let Some((before, number)) = last.replace((timestamp, sequence)) {
            let packets = u32::from(sequence.wrapping_sub(number));
            assert_eq!(timestamp.wrapping_sub(before), packets * 48);
        }
        read += 1;
    }
    assert_eq!(sender.stream().frames_per_packet, 48);
}

/// AES67-2023 6.3: a multicast sender that is asked to reports to its
/// group, on the port after the stream's, and the
/// report's two times are one instant. One that is not asked says nothing,
/// and a receiver of either plays on and reports to nobody.
#[test]
fn a_group_is_reported_to_only_when_asked() {
    let Some(interface) = interface() else { return };
    let open = |name: &str, last, asked| {
        let mut config = SendConfig::new(name, 2);
        config.destination = Some(Ipv4Addr::new(239, 69, 249, last));
        config.port = 40_170;
        assert!(!config.multicast_reports, "off unless asked for");
        config.multicast_reports = asked;
        SendSession::open(interface, config, None, free_running()).unwrap()
    };
    let (mut asked, mut not) = (open("reports", 61, true), open("none", 62, false));
    let info = asked.stream().clone();
    let heard = |info: &anyway_stream::proto::sdp::StreamInfo| {
        let port = info.port + 1;
        let socket = net::open_receiver(info.destination, port, interface, false).unwrap();
        socket.set_nonblocking(true).unwrap();
        socket
    };
    let (reports, silent) = (heard(&info), heard(not.stream()));
    let receiver = ReceiveSession::start(interface, &info, None, stream_timed()).unwrap();
    let mut tone = Tone::new(1000.0, -20.0, 48_000, 2);
    let (mut report, mut all) = ([0u8; 1500], Vec::new());
    let began = Instant::now();
    // The first report is due within 3.1 s, the second 6.2 s after it.
    while began.elapsed() < Duration::from_millis(9_500) {
        asked.send_next(&mut tone);
        not.send_next(&mut tone);
        while let Ok(length) = reports.recv(&mut report) {
            all.push(report[..length].to_vec());
        }
    }
    assert!((2..=5).contains(&all.len()), "{} reports", all.len());
    for report in &all {
        let word = |at: usize| u32::from_be_bytes(report[at..at + 4].try_into().unwrap());
        // A sender report with no reception block, and an SDES; no goodbye.
        assert_eq!(report[..4], [0x80, 200, 0, 6]);
        assert_eq!(report[29], 202);
        assert_eq!(report.len(), 28 + 4 * (usize::from(report[31]) + 1));
        let utc = f64::from(word(8)) - 2_208_988_800.0 + f64::from(word(12)) / 4_294_967_296.0;
        let tai = utc + f64::from(net::tai_offset().seconds);
        let frames = (tai * 48_000.0).rem_euclid(4_294_967_296.0) - f64::from(word(16));
        assert!(frames.abs() < 2.0, "{frames} frames apart");
        assert!(word(20) > 0 && word(24) == word(20) * 288);
    }
    assert!(silent.recv(&mut report).is_err(), "nobody asked");
    assert!(wait_for(|| receiver.counts().packets >= asked.sent()));
    assert_eq!(receiver.counts().lost, asked.stalled_packets());
}

/// ST 2110-10 6.2: RTCP on the network, on the stream's own port and the
/// next, disturbs no receiver.
#[test]
fn rtcp_beside_and_among_the_media_is_ignored() {
    let Some(interface) = interface() else { return };
    let mut config = SendConfig::new("rtcp", 2);
    config.destination = Some(Ipv4Addr::new(239, 69, 249, 60));
    config.port = 40_160;
    let mut sender = SendSession::open(interface, config, None, free_running()).unwrap();
    let info = sender.stream().clone();
    let receiver = ReceiveSession::start(interface, &info, None, stream_timed()).unwrap();
    let rtcp = net::open_sender(interface, 1, 0).unwrap();
    // The stream's SSRC, off its first packet.
    let listener = net::open_receiver(info.destination, info.port, interface, false).unwrap();
    listener
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    while sender
        .send_next(&mut Tone::new(1000.0, -20.0, 48_000, 2))
        .resynced
    {}
    let mut first = [0u8; 2048];
    assert!(listener.recv(&mut first).unwrap() > 12);
    let ssrc = &first[8..12];
    // A sender report (200) with an SDES (202) after it, a receiver report
    // (201) and a BYE (203), of the stream's own size and less, and with its
    // SSRC wherever one could be read: only the packet type tells them from
    // the media.
    let report = |kind: u8, words: u16| {
        let mut bytes = vec![0x80, kind];
        bytes.extend(words.to_be_bytes());
        bytes.extend(ssrc.repeat(usize::from(words)));
        bytes
    };
    let compound = [report(200, 6), report(202, 3)].concat();
    let kinds = [compound, report(201, 1), report(203, 1), report(200, 74)];
    let mut source = Pattern {
        encoding: Encoding::L24,
        channels: 2,
        next: 0,
    };
    let mut others = 0u64;
    let began = Instant::now();
    while began.elapsed() < Duration::from_millis(500) {
        sender.send_next(&mut source);
        for port in [info.port, info.port + 1] {
            let bytes = &kinds[others as usize % kinds.len()];
            rtcp.send_to(bytes, (info.destination, port)).unwrap();
        }
        others += 1;
    }
    assert!(wait_for(|| receiver.counts().packets >= sender.sent()));
    let counts = receiver.counts();
    assert_eq!(counts.packets, sender.sent(), "{counts:?}");
    assert_eq!(
        (
            counts.lost,
            counts.timestamp_jumps,
            counts.sequence_restarts,
            counts.ssrc_changes
        ),
        (sender.stalled_packets(), 0, 0, 0),
        "{counts:?}"
    );
    last_audio_is_the_pattern(&receiver, 9_600, counts.lost * 48);
}

/// ST 2110-10 6.2: each stream has a group and port of its own, and one
/// SSRC there: two sent at once with nothing chosen share neither.
#[test]
fn two_streams_never_share_a_group_and_port() {
    let Some(interface) = interface() else { return };
    let mut seen = std::collections::HashSet::new();
    let sessions: Vec<SendSession> = (0..32)
        .map(|n| {
            let config = SendConfig::new(format!("stream {n}"), 2);
            SendSession::open(interface, config, None, free_running()).unwrap()
        })
        .collect();
    for session in &sessions {
        let stream = session.stream();
        assert!(
            seen.insert((stream.destination, stream.port)),
            "{} again",
            stream.destination
        );
    }
    let mut config = SendConfig::new("one ssrc", 2);
    config.destination = Some(Ipv4Addr::new(239, 69, 249, 61));
    let ssrcs: std::collections::HashSet<Vec<u8>> = captured(config, 200)
        .iter()
        .map(|packet| packet[8..12].to_vec())
        .collect();
    assert_eq!(ssrcs.len(), 1);
}

/// AES67-2023 7.1, Annex G.4 R3: a receiver should take 44.1 kHz L16 in
/// 1 ms packets at every count from 1 to 8 channels. Each is sent from a
/// [`SendSession`] and received bit for bit, on loopback, timed from the
/// stream's packets, in groups of its own (239.69.234.x).
#[test]
fn l16_at_44_1_khz_in_1_ms_packets_is_received_exact_at_every_count_to_8() {
    if interface().is_none() {
        return;
    }
    for channels in 1..=8u16 {
        let mode = Mode {
            rate: 44_100,
            encoding: Encoding::L16,
            channels,
            packet_us: 1000,
        };
        loop_back(Ipv4Addr::new(239, 69, 234, channels as u8), mode, 0.3);
    }
}

/// AES67-2023 6.1 (PICS 6.1-10): a stream may be sent to, and received
/// from, any group in 239.0.0.0/8, not only 239.69.x.x where the other
/// tests here sit. One at the bottom of the range, either side of its
/// middle, and near its top (below the SAP group 239.255.255.255), each
/// sent from a [`SendSession`] and received bit for bit, on loopback.
#[test]
fn streams_anywhere_in_239_slash_8_are_sent_and_received_exact() {
    if interface().is_none() {
        return;
    }
    for group in [
        Ipv4Addr::new(239, 0, 0, 1),
        Ipv4Addr::new(239, 127, 255, 1),
        Ipv4Addr::new(239, 128, 0, 1),
        Ipv4Addr::new(239, 255, 254, 1),
    ] {
        let mode = Mode {
            rate: 48_000,
            encoding: Encoding::L24,
            channels: 2,
            packet_us: 1000,
        };
        loop_back(group, mode, 0.3);
    }
}

/// AES67 clause 7.5 (which ST 2110-30 clause 6.2.1 makes binding): a
/// receiver holds at least 3 packet times, and should hold 20 or 20 ms,
/// whichever is less; a sender may vary its timing by up to 17 packet
/// times. At 125 µs (levels B to CX), packets that arrive up to 19 packet
/// times out of their order, and a run of 17 held back and sent at once,
/// are all placed: none lost, none refused, the audio bit for bit.
#[test]
fn packets_up_to_20_packet_times_out_of_place_at_125_us_are_all_placed() {
    let Some(interface) = interface() else { return };
    let group = Ipv4Addr::new(239, 69, 230, 200);
    let mut info = stream(interface, group);
    info.channels = 8;
    info.frames_per_packet = 6;
    let receiver =
        ReceiveSession::start(interface, &info, None, stream_timed()).expect("the receiver starts");
    let socket = net::open_sender(interface, 1, 0).expect("a sender socket");
    let channels = 8usize;
    let packet = |n: u32| {
        let mut bytes = vec![0u8; 12 + 6 * channels * 3];
        anyway_stream::proto::rtp::RtpHeader {
            marker: false,
            payload_type: 97,
            sequence: n as u16,
            timestamp: 60_000 + n * 6,
            ssrc: 0x2110_0030,
        }
        .write(&mut bytes);
        for (k, sample) in bytes[12..].as_chunks_mut::<3>().0.iter_mut().enumerate() {
            let (frame, c) = (n * 6 + (k / channels) as u32, k % channels);
            let value = pattern(Encoding::L24, frame, c);
            *sample = [(value >> 16) as u8, (value >> 8) as u8, value as u8];
        }
        bytes
    };
    // The first packet alone, so that the stream starts from it.
    let send = |n: u32| {
        socket
            .send_to(&packet(n), (group, info.port))
            .expect("sent");
    };
    send(0);
    let reader = receiver.reader();
    wait_for(|| reader.head().is_some());
    // Blocks of 20 packets (2.5 ms), each sent last to first: the first
    // of a block is 19 packet times behind where it belongs.
    let mut order: Vec<u32> = Vec::new();
    for block in 0..10u32 {
        order.extend((1 + block * 20..1 + (block + 1) * 20).rev());
    }
    // Then 17 held back and sent at once, a packet time apart before.
    order.extend(201..201 + 17);
    for (i, &n) in order.iter().enumerate() {
        send(n);
        // Paced at about the packet time, so that the socket buffer is
        // never what is tested (a few at a time).
        if i % 4 == 3 && n <= 200 {
            std::thread::sleep(Duration::from_micros(500));
        }
    }
    let last = 217u32;
    wait_for(|| receiver.counts().packets > u64::from(last));
    let counts = receiver.counts();
    assert_eq!(counts.packets, u64::from(last) + 1, "{counts:?}");
    assert_eq!(
        (
            counts.lost,
            counts.rejected,
            counts.too_late,
            counts.duplicates
        ),
        (0, 0, 0, 0),
        "{counts:?}"
    );
    assert!(counts.reordered >= 10 * 19, "{counts:?}");
    let mut reader = receiver.reader();
    let frames = (last as usize + 1) * 6;
    let mut audio = vec![0f32; frames * channels];
    reader.read(60_000, &mut audio);
    for (frame, samples) in audio.chunks_exact(channels).enumerate() {
        for (c, sample) in samples.iter().enumerate() {
            let want = pattern(Encoding::L24, frame as u32, c) as f32 / scale(Encoding::L24);
            assert_eq!(*sample, want, "frame {frame} channel {c}");
        }
    }
}

/// ST 2110-30 Table 2's sender levels at 125 µs, as Stream sends them:
/// B (48 kHz, 8 channels), BX (96 kHz, 8), C (48 kHz, 64), CX (96 kHz, 32),
/// each at the most channels of its level.
const LEVELS_AT_125_US: [(&str, u32, u16); 4] = [
    ("B", 48_000, 8),
    ("BX", 96_000, 8),
    ("C", 48_000, 64),
    ("CX", 96_000, 32),
];

/// What one level's send measured.
#[derive(Debug)]
struct Timing {
    level: &'static str,
    realtime: bool,
    /// Packets sent, and those skipped by a stall past 100 ms.
    sent: u64,
    stalled: u64,
    /// How late the sending thread woke for a packet, worst and mean (ns).
    late_worst_ns: i64,
    late_mean_ns: i64,
    /// The receive side's TS-DF over the whole seconds received (ns), and
    /// how many there were.
    ts_df_worst_ns: u64,
    ts_df_periods: u64,
    lost: u64,
    /// Sequence and timestamp regularity, by the receiver: restarts and
    /// timestamp jumps.
    irregular: u64,
}

/// Sends each of [`LEVELS_AT_125_US`] for `seconds` from a [`SendSession`]
/// on a real-time thread where the system grants one, received through
/// the stream's description on the same machine. The receive side's
/// arrivals are the kernel's stamps, so its TS-DF (EBU Tech 3337 clause
/// 3.1) is the sender's packet timing as it left (on loopback nothing is
/// in between), and its counts say whether sequence numbers and
/// timestamps kept their regular steps.
fn send_at_125_us(first_group: u8, seconds: f64) -> Vec<Timing> {
    let interface = interface().expect("checked by the caller");
    let realtime = anyway_stream::realtime::promote_current_thread(125_000, 20_000);
    let mut measured = Vec::new();
    for (i, (level, rate, channels)) in LEVELS_AT_125_US.into_iter().enumerate() {
        let frames = send_session::frames_for_packet_time(rate, 125).expect("125 µs");
        let mut config = SendConfig::new("timing test", channels);
        config.destination = Some(Ipv4Addr::new(239, 69, 245, first_group + i as u8));
        config.sample_rate = rate;
        config.encoding = Encoding::L24;
        config.frames_per_packet = frames;
        let mut sender = SendSession::open(interface, config, None, free_running())
            .unwrap_or_else(|e| panic!("level {level}: {e}"));
        let described = anyway_stream::proto::sdp::Sdp::parse(&sender.stream().to_sdp())
            .expect("the SDP parses")
            .streams()
            .remove(0);
        let receiver = ReceiveSession::start(interface, &described, None, stream_timed())
            .unwrap_or_else(|e| panic!("level {level}: {e}"));
        let mut source = Pattern {
            encoding: Encoding::L24,
            channels: channels as usize,
            next: 0,
        };
        // The first call times the stream from now (a resync, not sent).
        while sender.send_next(&mut source).resynced {}
        let (mut worst, mut total, mut timed) = (0i64, 0i64, 0i64);
        let began = Instant::now();
        while began.elapsed().as_secs_f64() < seconds {
            let sent = sender.send_next(&mut source);
            if !sent.resynced {
                worst = worst.max(sent.late_ns);
                total += sent.late_ns;
                timed += 1;
            }
        }
        let sent = sender.sent();
        wait_for(|| receiver.counts().packets >= sent);
        let counts = receiver.counts();
        measured.push(Timing {
            level,
            realtime,
            sent,
            stalled: sender.stalled_packets(),
            late_worst_ns: worst,
            late_mean_ns: total / timed.max(1),
            ts_df_worst_ns: counts.ts_df_worst_ns,
            ts_df_periods: counts.ts_df_periods,
            lost: counts.lost,
            irregular: counts.restarts(),
        });
    }
    for t in &measured {
        eprintln!(
            "level {} at 125 µs (real-time scheduling {}): {} packets, {} stalled, {} lost; \
             wake lateness mean {:.1} µs, worst {:.1} µs; TS-DF worst {:.1} µs over {} s \
             ({:.2} packet times)",
            t.level,
            if t.realtime { "granted" } else { "refused" },
            t.sent,
            t.stalled,
            t.lost,
            t.late_mean_ns as f64 / 1e3,
            t.late_worst_ns as f64 / 1e3,
            t.ts_df_worst_ns as f64 / 1e3,
            t.ts_df_periods,
            t.ts_df_worst_ns as f64 / 125e3,
        );
    }
    measured
}

/// AES67 clause 7.5's sender bound, which ST 2110-30 clause 6.2.1 makes
/// binding at levels B to CX: packets vary from their timestamps' spacing
/// by at most 17 packet times or 17 ms, whichever is less: 2.125 ms at
/// 125 µs.
const SEVENTEEN_PACKET_TIMES_NS: u64 = 17 * 125_000;

/// The sender at 125 µs, every level Stream sends (B, BX, C, CX), for 3
/// whole seconds each, measured as RP 2110-25 clause 4.11.1 says (TS-DF,
/// EBU Tech 3337) on the receive side.
///
/// With `ANYWAY_STREAM_EXPECT_REALTIME=1` (CI's Linux container, which
/// grants real-time scheduling; run there in release): real-time
/// scheduling must be granted, and at every level the worst second's
/// TS-DF and the sending thread's worst wake must stay under AES67's 17
/// packet times (2.125 ms), with no stall, no loss, and the sequence
/// numbers and timestamps in their regular steps throughout. Without it
/// (a developer's machine, the macOS and Windows runners, a debug build):
/// the same is measured and printed, and only the measurement itself is
/// asserted (whole seconds measured, timestamps regular): an ordinary
/// thread on a shared machine is no evidence either way. The 1 packet
/// time AES67 recommends is asserted by
/// `sender_at_125_us_within_one_packet_time`, on a quiet machine.
#[test]
fn sender_at_125_us_within_17_packet_times() {
    if interface().is_none() {
        return;
    }
    let strict = env_alias::var("ANYWAY_STREAM_EXPECT_REALTIME").is_ok_and(|v| v == "1");
    for t in send_at_125_us(10, 3.2) {
        assert!(t.ts_df_periods >= 2, "{t:?}: whole seconds measured");
        assert_eq!(t.irregular, 0, "{t:?}: a restart or timestamp jump");
        if strict {
            assert!(t.realtime, "{t:?}: real-time scheduling was refused");
            assert_eq!((t.stalled, t.lost), (0, 0), "{t:?}");
            assert!(
                t.ts_df_worst_ns < SEVENTEEN_PACKET_TIMES_NS,
                "{t:?}: TS-DF over 17 packet times"
            );
            assert!(
                (t.late_worst_ns as u64) < SEVENTEEN_PACKET_TIMES_NS,
                "{t:?}: a packet left over 17 packet times late"
            );
        }
    }
}

/// AES67 clause 7.5's recommendation at 125 µs: within 1 packet time
/// (125 µs) of TS-DF, at every level, for 10 seconds each. Ignored: it
/// needs a quiet machine that grants real-time scheduling (an rtprio
/// limit or CAP_SYS_NICE), and is run by hand in release:
/// `cargo test --release -p anyway-stream --test rates -- --ignored --nocapture one_packet_time`.
#[test]
#[ignore = "a bench measurement: a quiet machine with real-time scheduling, run by hand in release"]
fn sender_at_125_us_within_one_packet_time() {
    if interface().is_none() {
        return;
    }
    for t in send_at_125_us(20, 10.2) {
        assert!(t.realtime, "{t:?}: real-time scheduling was refused");
        assert_eq!((t.stalled, t.lost, t.irregular), (0, 0, 0), "{t:?}");
        assert!(t.ts_df_periods >= 9, "{t:?}");
        assert!(
            t.ts_df_worst_ns <= 125_000,
            "{t:?}: TS-DF over 1 packet time"
        );
    }
}

/// The CPU time this thread has used, in nanoseconds.
#[cfg(unix)]
#[allow(clippy::unnecessary_cast)] // the fields are narrower on some systems
fn thread_cpu_ns() -> i64 {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: fills in one timespec.
    unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut now) };
    now.tv_sec as i64 * 1_000_000_000 + now.tv_nsec as i64
}

/// What 8,000 packets a second cost, measured and printed (run with
/// `--nocapture` to read it): the sending thread's CPU time per packet
/// and how late packets left, for 64 channels of L24 at 48 kHz in 125 µs
/// packets; and the time [`anyway_stream::receiver::Receiver::push`] takes for
/// one such packet. Asserted only loosely (the machine running the tests
/// may be busy): what arrives is exact, and the sender uses less than the
/// whole of its thread. Ignored: timing depends on the machine, so it is
/// run by hand and its numbers reported (README, "State").
#[cfg(unix)]
#[test]
#[ignore = "a measurement, run by hand: cargo test --release -p anyway-stream --test rates -- --ignored --nocapture eight"]
fn eight_thousand_packets_a_second_are_measured() {
    use anyway_stream::receiver::{Receiver, ReceiverConfig};
    if interface().is_none() {
        return;
    }
    let mode = Mode {
        rate: 48_000,
        encoding: Encoding::L24,
        channels: 64,
        packet_us: 125,
    };
    // As `anyway send` asks: granted where the user may (an rtprio
    // limit, or CAP_SYS_NICE), refused elsewhere.
    let realtime = anyway_stream::realtime::promote_current_thread(125_000, 20_000);
    let (cpu_before, wall) = (thread_cpu_ns(), Instant::now());
    let (worst, mean, sent) = loop_back(Ipv4Addr::new(239, 69, 245, 1), mode, 2.0);
    let cpu = thread_cpu_ns() - cpu_before;
    let wall = wall.elapsed().as_nanos() as i64;
    eprintln!(
        "send 48 kHz L24 64 ch 125 µs (real-time scheduling {}): {sent} packets, sending \
         thread CPU {:.1} µs a packet ({:.0} % of the thread), lateness mean {:.1} µs, worst \
         {:.1} µs",
        if realtime { "granted" } else { "refused" },
        cpu as f64 / sent as f64 / 1e3,
        100.0 * cpu as f64 / wall as f64,
        mean as f64 / 1e3,
        worst as f64 / 1e3
    );
    assert!(cpu < wall, "the sender used {cpu} ns of CPU in {wall} ns");

    let mut receiver = Receiver::new(ReceiverConfig::new(97, Encoding::L24, 64, 48_000, 24_000));
    let mut packet = vec![0u8; 12 + 6 * 64 * 3];
    let n = 40_000u32;
    let began = Instant::now();
    for p in 0..n {
        anyway_stream::proto::rtp::RtpHeader {
            marker: false,
            payload_type: 97,
            sequence: p as u16,
            timestamp: p * 6,
            ssrc: 7,
        }
        .write(&mut packet);
        receiver
            .push(&packet, p as i64 * 125_000, None)
            .expect("taken");
    }
    let push_ns = began.elapsed().as_nanos() as f64 / n as f64;
    eprintln!("receive 48 kHz L24 64 ch 125 µs: Receiver::push {push_ns:.0} ns a packet");
    assert_eq!(receiver.stats().packets, n as u64);
}

/// The 32-bit RTP timestamp wraps every 2^32 frames: about 6.2 hours at
/// 192 kHz, 12.4 at 96 kHz (24.9 at 48 kHz). Across a wrap, with time
/// simulated (no waiting): the media clock's timestamps run on through it,
/// a receiver counts no loss, jump or restart and holds the audio either
/// side of it bit for bit, its transits stay small, and a clock recovered
/// from the stream's packets carries straight on.
#[test]
fn timestamps_wrap_cleanly_at_96_and_192_khz() {
    use anyway_stream::receiver::{Receiver, ReceiverConfig};
    use anyway_stream::stream_clock::StreamClock;
    for rate in [96_000u32, 192_000] {
        let frames = rate / 1000; // 1 ms packets
        let media = MediaClock {
            sample_rate: rate,
            offset: 0x1234_5678,
        };
        // A PTP time half a second before the timestamp wraps.
        let to_wrap = u32::MAX - media.timestamp_at(0);
        let start_ns = media.ptp_ns(i64::from(to_wrap) + 1 - i64::from(rate / 2));
        let first_frame = media.frame(start_ns);
        let mut receiver = Receiver::new(ReceiverConfig::new(
            97,
            Encoding::L24,
            1,
            rate,
            rate as usize / 2,
        ));
        let mut clock = StreamClock::new(rate, false);
        let local_offset = -5_000_000_000_000i64; // local time is PTP time less this
        let mut packet = vec![0u8; 12 + frames as usize * 3];
        let mut timestamps = Vec::new();
        for p in 0..1000i64 {
            let frame = first_frame + p * i64::from(frames);
            let timestamp = media.timestamp(frame);
            timestamps.push(timestamp);
            anyway_stream::proto::rtp::RtpHeader {
                marker: false,
                payload_type: 97,
                sequence: p as u16,
                timestamp,
                ssrc: 9,
            }
            .write(&mut packet);
            for (f, sample) in packet[12..].as_chunks_mut::<3>().0.iter_mut().enumerate() {
                let value = pattern(Encoding::L24, (frame + f as i64) as u32, 0);
                *sample = value.to_be_bytes()[1..].try_into().unwrap();
            }
            // Leaves once its last frame is due, arrives 300 µs later.
            let arrival_ptp = media.ptp_ns(frame + i64::from(frames)) + 300_000;
            let arrival = arrival_ptp - local_offset;
            receiver
                .push(&packet, arrival, Some(media.timestamp_at(arrival_ptp)))
                .expect("taken");
            clock.packet(arrival, timestamp);
        }
        assert!(
            timestamps.windows(2).any(|w| w[1] < w[0]),
            "{rate} Hz: the timestamps wrapped"
        );
        let counts = receiver.counts();
        assert_eq!(
            (
                counts.lost,
                counts.timestamp_jumps,
                counts.sequence_restarts,
                counts.too_late
            ),
            (0, 0, 0, 0),
            "{rate} Hz: {counts:?}"
        );
        let (low, high) = receiver.stats().transit_frames.expect("transits");
        assert!(
            low >= 0 && high as u32 <= frames + rate / 1000,
            "{rate} Hz: transits {low}..{high} frames"
        );
        // The 100 ms either side of the wrap, read through it.
        let around = media
            .timestamp(i64::from(to_wrap) + 1)
            .wrapping_sub(rate / 10);
        assert!(
            around.wrapping_add(rate / 5) < around,
            "{rate} Hz: spans the wrap"
        );
        let mut audio = vec![0f32; rate as usize / 5];
        receiver.reader().read(around, &mut audio);
        let first = media.frame(media.ptp_ns(0)) + i64::from(around.wrapping_sub(media.offset));
        for (i, sample) in audio.iter().enumerate() {
            let want = pattern(Encoding::L24, (first + i as i64) as u32, 0) as f32 / 8_388_608.0;
            assert_eq!(
                *sample, want,
                "{rate} Hz: frame {i} of the 200 ms around the wrap"
            );
        }
        // The recovered clock: one model across the wrap, no restart, and
        // a second of arrivals is a second of the stream's time.
        assert_eq!(clock.restarts(), 0, "{rate} Hz");
        let model = clock.model().expect("a model");
        let (a, b) = (
            media.ptp_ns(first_frame) - local_offset,
            media.ptp_ns(first_frame + i64::from(rate)) - local_offset,
        );
        let second = model.ptp_ns(b) - model.ptp_ns(a);
        assert!(
            (second - 1_000_000_000).abs() < 1_000_000,
            "{rate} Hz: a second came out as {second} ns"
        );
    }
}

/// AES67-2023 clause 8.1: a=ptime in milliseconds, accurate to under half
/// a sample period so that ptime x rate rounds to the frames sent, the
/// fractional part left out where it is not needed; and other forms than
/// its Table 4's examples read correctly. Every packet time sent, at every
/// rate sent, as written (pinned), within that accuracy, and read back;
/// and Table 4's own forms (0.12, 0.25, 0.33, 1, 4 at 48 and 96 kHz;
/// 0.13, 0.27, 0.36, 1.09, 4.35 at 44.1 kHz) read as the same frames.
/// `anyway-stream-proto` writes microseconds, cut to whole ones and trailing
/// zeros dropped ("1.088" at 44.1 kHz where Table 4 shows "1.09"): both
/// meet clause 8.1; the form written is the frozen crate's.
#[test]
fn ptime_is_written_and_read_as_aes67_clause_8_1_asks() {
    use anyway_stream::proto::sdp::Sdp;
    let family_48 = ["0.125", "0.25", "0.333", "1", "4"];
    let family_44 = ["0.136", "0.272", "0.362", "1.088", "4.353"];
    let table_4_48 = ["0.12", "0.25", "0.33", "1", "4"];
    let table_4_44 = ["0.13", "0.27", "0.36", "1.09", "4.35"];
    for rate in send_session::SEND_RATES {
        let (written, table) = if rate.is_multiple_of(48_000) {
            (family_48, table_4_48)
        } else {
            (family_44, table_4_44)
        };
        for (i, us) in [125, 250, 333, 1000, 4000].into_iter().enumerate() {
            let frames = send_session::frames_for_packet_time(rate, us).unwrap();
            let mut stream = stream(Ipv4Addr::new(192, 0, 2, 1), Ipv4Addr::new(239, 69, 1, 1));
            stream.sample_rate = rate;
            stream.frames_per_packet = frames;
            let sdp = stream.to_sdp();
            let ptime = sdp
                .lines()
                .find_map(|line| line.strip_prefix("a=ptime:"))
                .expect("a ptime");
            assert_eq!(ptime, written[i], "{rate} Hz, {us} µs");
            let ms: f64 = ptime.parse().unwrap();
            let error = ms * f64::from(rate) / 1000.0 - f64::from(frames);
            assert!(
                error.abs() < 0.5,
                "{rate} Hz {us} µs: {ptime} is {error} frames off"
            );
            let read = |text: &str| {
                let sdp = sdp.replace(&format!("a=ptime:{ptime}"), &format!("a=ptime:{text}"));
                Sdp::parse(&sdp).unwrap().streams()[0].frames_per_packet
            };
            assert_eq!(read(ptime), frames, "{rate} Hz {us} µs: ours read back");
            if rate == 48_000 || rate == 96_000 || rate == 44_100 {
                assert_eq!(
                    read(table[i]),
                    frames,
                    "{rate} Hz {us} µs: Table 4's {}",
                    table[i]
                );
            }
        }
    }
}
