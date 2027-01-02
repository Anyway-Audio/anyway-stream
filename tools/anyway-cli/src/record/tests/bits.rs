// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! From the packets on the wire to the bytes in the files, bit for bit:
//! every value of L16 and of L24, and of 32-bit float every kind of value
//! and millions of random patterns; over one path, and over two of which each
//! loses packets.

use std::collections::VecDeque;

use anyway_stream::proto::pcm::{self, Encoding};
use anyway_stream::receive_session::Leg;

use super::*;

const CHANNELS: usize = 64;
/// Frames of a packet: 64 floats of these fit what a session takes.
const HALF: i64 = PACKET / 2;
/// Frames are told apart up to here, by the stream beside it.
const FRAMES: i64 = 1 << 22;

/// Kinds of float a careless conversion changes: both zeros, infinities,
/// quiet and signalling NaNs with payloads, the smallest and the largest
/// subnormal and normal numbers, and those about full scale.
const SPECIAL: [u32; 26] = [
    0x0000_0000,
    0x8000_0000,
    0x7F80_0000,
    0xFF80_0000,
    0x7FC0_0000,
    0xFFC0_0000,
    0x7F80_0001,
    0xFF80_0001,
    0x7FBF_FFFF,
    0xFFBF_FFFF,
    0x7FFF_FFFF,
    0xFFFF_FFFF,
    0x7FC1_2345,
    0x0000_0001,
    0x8000_0001,
    0x007F_FFFF,
    0x807F_FFFF,
    0x0080_0000,
    0x8080_0000,
    0x7F7F_FFFF,
    0xFF7F_FFFF,
    0x3F80_0000,
    0xBF80_0000,
    0x3F80_0001,
    0xBF80_0001,
    0x3F7F_FFFF,
];

/// The sample sent in `channel` of `frame`: the wire's bits, in the lowest
/// of the word.
fn wire(encoding: Encoding, frame: i64, channel: usize) -> u32 {
    let n = (frame.rem_euclid(FRAMES) as u64) * CHANNELS as u64 + channel as u64;
    match encoding {
        Encoding::L16 => n as u32 & 0xFFFF,
        Encoding::L24 => n as u32 & 0xFF_FFFF,
        _ if n.is_multiple_of(101) => SPECIAL[(n / 101) as usize % SPECIAL.len()],
        _ => {
            // SplitMix64: patterns without a pattern.
            let mut z = n.wrapping_mul(0x9E37_79B9_7F4A_7C15);
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            (z ^ (z >> 31)) as u32
        }
    }
}

fn octets(encoding: Encoding) -> usize {
    encoding.bytes_per_sample()
}

/// The same sample as the file is to have it.
fn kept(encoding: Encoding, frame: i64, channel: usize) -> Vec<u8> {
    let bits = wire(encoding, frame, channel).to_le_bytes();
    match encoding {
        // The 16 bits, and eight zeros below them.
        Encoding::L16 => vec![0, bits[0], bits[1]],
        Encoding::L24 => bits[..3].to_vec(),
        _ => bits.to_vec(),
    }
}

/// Sends the wide stream to `ports` until dropped. To two, each lacks every
/// third packet (never the same one), and the second is 1.5 ms behind.
fn send_wide(encoding: Encoding, ports: Vec<u16>, clock: Arc<Common>) -> Sending {
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = stop.clone();
    let thread = std::thread::spawn(move || {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let model = clock.clock().unwrap();
        let start = model.ptp_ns(local_now_ns()) / 1_000_000;
        let mut behind: VecDeque<Option<Vec<u8>>> = VecDeque::from([None, None, None]);
        for n in 0i64.. {
            if stopped.load(Ordering::Relaxed) {
                return;
            }
            let first = start * PACKET + n * HALF;
            let mut packet = vec![0x80, 98];
            packet.extend((n as u16).to_be_bytes());
            packet.extend((first as u32).to_be_bytes());
            packet.extend(7u32.to_be_bytes());
            for frame in first..first + HALF {
                for channel in 0..CHANNELS {
                    let bits = wire(encoding, frame, channel).to_be_bytes();
                    packet.extend(&bits[4 - octets(encoding)..]);
                }
            }
            anyway_stream::net::sleep_until(model.local_ns(start * 1_000_000 + (n + 1) * 500_000));
            if ports.len() == 1 || n % 3 != 0 {
                let _ = socket.send_to(&packet, ("127.0.0.1", ports[0]));
            }
            if let Some(port) = ports.get(1) {
                behind.push_back((n % 3 != 1).then_some(packet));
                if let Some(packet) = behind.pop_front().flatten() {
                    let _ = socket.send_to(&packet, ("127.0.0.1", *port));
                }
            }
        }
    });
    Sending {
        stop,
        thread: Some(thread),
    }
}

/// Records a stream of 64 channels beside one that tells which frame is
/// which, compares every bit, and gives the values that were in the files.
fn compared(
    name: &str,
    encoding: Encoding,
    paths: usize,
    one_file: bool,
    seconds: u64,
) -> Vec<u32> {
    // One at a time: without optimisation a recorder of 64 channels takes most of a processor
    // core, and two of them on a small machine fall behind by more than a session keeps. What is
    // tested is the bits, not the speed.
    static ALONE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _alone = ALONE.lock().unwrap_or_else(|failed| failed.into_inner());
    let clock = common();
    let beside = Stream {
        name: "beside",
        offset: Some(0),
        script: |_| Some(PLAIN),
    };
    let beside = describe(&beside, port());
    let ports: Vec<u16> = (0..paths).map(|_| port()).collect();
    let described = |port: u16| {
        let text = beside
            .text
            .replace("s=beside", "s=wide")
            .replace(&beside.stream.port.to_string(), &port.to_string())
            .replace("a=ptime:1", "a=ptime:0.5")
            .replace(
                "L24/48000/2",
                &format!("{}/48000/{CHANNELS}", encoding.name()),
            );
        let sdp = Sdp::parse(&text).unwrap();
        let info = sdp.streams().remove(0);
        assert_eq!(
            (info.encoding, usize::from(info.channels)),
            (encoding, CHANNELS)
        );
        (StreamDescription::from_sdp(&sdp, &info), info)
    };
    let options = || {
        let mut options = receive_options(RATE as u32);
        options.no_reports = true;
        options
    };
    let start_one = |description: StreamDescription, stream| {
        let target = ReceiveTarget::one(Ipv4Addr::LOCALHOST, stream);
        let timed = ReceiveClock::Host(clock.clone());
        ReceiveSession::start_with(target, timed, options(), description).unwrap()
    };
    let (description, wide) = described(ports[0]);
    let session = if paths == 1 {
        start_one(description, &wide)
    } else {
        let legs: Vec<Leg> = ports
            .iter()
            .map(|port| Leg::new(Ipv4Addr::LOCALHOST, &described(*port).1))
            .collect();
        let class = redundant::class_of("a");
        ReceiveSession::start_redundant(
            &legs,
            ReceiveClock::Host(clock.clone()),
            options(),
            RedundancyOptions::new(class),
            description,
        )
        .unwrap()
    };
    let tracks = vec![
        Track::new(0, "wide".into(), &wide, one_file, session),
        Track::new(
            1,
            "beside".into(),
            &beside.stream,
            one_file,
            start_one(beside.described.clone(), &beside.stream),
        ),
    ];
    let script: Script = |_| Some(PLAIN);
    let _sending = (
        send(vec![(script, beside.stream.port)], clock.clone()),
        send_wide(encoding, ports, clock.clone()),
    );
    let folder = Folder::new(name);
    let line = Line::new(Some(clock.clone()), [RATE as u32; 2].into_iter());
    let dir = &folder.0;
    record(
        tracks,
        line,
        dir,
        one_file,
        Some(seconds),
        &|| false,
        &mut |_| {},
    )
    .unwrap();

    let list = std::fs::read_to_string(dir.join(LIST)).unwrap();
    assert!(list.contains("\"wide\": no gaps"), "{list}");
    let files = |name: &str, channels: usize| -> Vec<Read> {
        let files = track_files(name, channels as u16, one_file);
        files.iter().map(|file| read(&dir.join(file))).collect()
    };
    let told: Vec<i32> = files("beside", 2)[0].samples.clone();
    let told = told.into_iter().step_by(if one_file { 2 } else { 1 });
    let first = judged(&[told.collect()]).0;

    let float = encoding == Encoding::F32;
    let width = if float { 4 } else { 3 };
    let files = files("wide", CHANNELS);
    let in_file = CHANNELS / files.len();
    let mut values = Vec::new();
    for (n, file) in files.iter().enumerate() {
        assert_eq!(usize::from(file.channels), in_file);
        assert_eq!((file.tag, file.bits), if float { (3, 32) } else { (1, 24) });
        let frames = seconds as usize * RATE as usize;
        assert_eq!(file.fact, float.then_some(frames as u64));
        assert_eq!(file.data.len(), frames * in_file * width);
        for (at, sample) in file.data.chunks(width).enumerate() {
            let frame = first + (at / in_file) as i64;
            let channel = n + at % in_file;
            let want = kept(encoding, frame, channel);
            assert!(
                sample == want,
                "{sample:x?} for {want:x?}: {frame}, {channel}"
            );
            values.push(wire(encoding, frame, channel));
        }
    }
    let marked = list.contains("not numbers");
    assert_eq!(marked, float, "{list}");
    values
}

/// Whether each value below `all` is among `values`.
fn has_all(values: &[u32], all: usize) -> bool {
    let mut seen = vec![false; all];
    values.iter().for_each(|value| seen[*value as usize] = true);
    seen.iter().all(|seen| *seen)
}

#[test]
fn all_65_536_values_of_l16_are_in_the_files() {
    for (name, paths, one_file) in [("l16", 1, false), ("l16-two", 2, true)] {
        let values = compared(name, Encoding::L16, paths, one_file, 2);
        assert!(has_all(&values, 1 << 16), "{name}");
    }
}

#[test]
fn all_16_777_216_values_of_l24_are_in_the_files() {
    for (name, paths, one_file) in [("l24", 1, true), ("l24-two", 2, false)] {
        let values = compared(name, Encoding::L24, paths, one_file, 6);
        assert!(has_all(&values, 1 << 24), "{name}");
    }
}

#[test]
fn every_kind_of_float_is_in_the_files_bit_for_bit() {
    for (name, paths, one_file) in [("f32", 1, false), ("f32-two", 2, true)] {
        let values = compared(name, Encoding::F32, paths, one_file, 6);
        assert!(values.len() > 18_000_000);
        let values: std::collections::HashSet<u32> = values.into_iter().collect();
        assert!(SPECIAL.iter().all(|bits| values.contains(bits)), "{name}");
        assert!(values.len() > 17_000_000, "{name}: {}", values.len());
    }
}

/// L20 packs two samples in five octets: read and written as the recording
/// does it, without a network.
#[test]
fn all_values_of_l20_are_kept_in_24_bits() {
    for value in 0..1u32 << 20 {
        let packed = u64::from(value) << 20 | u64::from(!value & 0xF_FFFF);
        let mut samples = [0f32; 2];
        pcm::decode_f32(Encoding::L20, &packed.to_be_bytes()[3..], &mut samples);
        let mut file = Vec::new();
        wav::put(samples[0], false, &mut file);
        assert_eq!(file, (value << 4).to_le_bytes()[..3]);
    }
}
