// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Recordings of streams sent on the loopback interface, unicast, by a
//! sender written here: every sample says which frame of the common clock
//! it is, so a track can be judged sample by sample.

use std::collections::BTreeMap;
use std::net::{Ipv4Addr, UdpSocket};
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::OnceLock;

use anyway_stream::clock::ClockModel;
use anyway_stream::receive_session::StreamDescription;

use super::line::{Arrival, Gap, Silences, Why};
use super::names::{at_text, file_part, stream_names, track_files, utc_text};
use super::*;

mod bits;

const RATE: i64 = 48_000;
/// Frames of a packet.
const PACKET: i64 = 48;
/// A PTP time in 2026, so that timestamps are as large as real ones.
const EPOCH_NS: i64 = 1_798_000_000_000_000_000;

/// The common clock: this computer's, with a time of its own.
struct Common(Mutexed);
type Mutexed = std::sync::Mutex<ClockModel>;

impl ClockSource for Common {
    fn clock(&self) -> Option<ClockModel> {
        Some(*self.0.lock().unwrap())
    }
    fn try_clock(&self) -> Option<Option<ClockModel>> {
        Some(self.clock())
    }
}

fn common() -> Arc<Common> {
    let model = ClockModel::fixed(local_now_ns(), EPOCH_NS);
    Arc::new(Common(std::sync::Mutex::new(model)))
}

/// A folder of its own on the disk, gone with the value.
struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> Folder {
        let dir = std::env::temp_dir().join(format!("anyway-record-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Folder(dir)
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A packet of a stream, as the sender decides on it.
#[derive(Clone, Copy)]
struct Sent {
    /// Added to the clock's frame for the timestamp.
    offset: u32,
    ssrc: u32,
    /// Added to the packet's number for the sequence number.
    sequence: u16,
    /// Milliseconds late.
    late: i64,
}

const PLAIN: Sent = Sent {
    offset: 0,
    ssrc: 7,
    sequence: 0,
    late: 0,
};

/// What of a stream is sent in the millisecond `ms` since the start.
type Script = fn(ms: i64) -> Option<Sent>;

struct Stream {
    name: &'static str,
    /// The media clock offset the description gives; `None`: no common clock.
    offset: Option<u32>,
    script: Script,
}

/// A free pair of ports on the loopback interface (the stream's, and the one
/// after it for RTCP).
fn port() -> u16 {
    static TAKEN: std::sync::Mutex<Vec<u16>> = std::sync::Mutex::new(Vec::new());
    loop {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = socket.local_addr().unwrap().port();
        let mut taken = TAKEN.lock().unwrap();
        if port.is_multiple_of(2)
            && !taken.contains(&port)
            && UdpSocket::bind(("127.0.0.1", port + 1)).is_ok()
        {
            taken.push(port);
            return port;
        }
    }
}

fn sample(frame: i64, channel: i64) -> i32 {
    // Never 0, which is silence.
    let value = ((frame * 2 + channel) * 2 + 1) & 0xFF_FFFF;
    ((value as i32) << 8) >> 8
}

fn describe(stream: &Stream, port: u16) -> Found {
    let clock = match stream.offset {
        Some(offset) => format!(
            "a=ts-refclk:ptp=IEEE1588-2008:00-00-00-FF-FE-00-00-01:0\r\n\
             a=mediaclk:direct={offset}\r\n"
        ),
        None => String::new(),
    };
    let text = format!(
        "v=0\r\no=- {port} 1 IN IP4 127.0.0.1\r\ns={}\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\n\
         m=audio {port} RTP/AVP 98\r\na=rtpmap:98 L24/{RATE}/2\r\na=ptime:1\r\n{clock}",
        stream.name
    );
    let sdp = Sdp::parse(&text).unwrap();
    let info = sdp.streams().remove(0);
    Found {
        described: StreamDescription::from_sdp(&sdp, &info),
        stream: info,
        text,
    }
}

/// Sends the streams until dropped, each millisecond at its time.
struct Sending {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Sending {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.thread.take().unwrap().join();
    }
}

fn send(streams: Vec<(Script, u16)>, clock: Arc<Common>) -> Sending {
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = stop.clone();
    let thread = std::thread::spawn(move || {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let model = clock.clock().unwrap();
        let start = model.ptp_ns(local_now_ns()) / 1_000_000;
        let mut later: BTreeMap<(i64, usize), Vec<Vec<u8>>> = BTreeMap::new();
        for ms in 0.. {
            if stopped.load(Ordering::Relaxed) {
                return;
            }
            anyway_stream::net::sleep_until(model.local_ns((start + ms + 1) * 1_000_000));
            for (n, (script, port)) in streams.iter().enumerate() {
                if let Some(sent) = script(ms) {
                    let frame = (start + ms) * PACKET;
                    let mut packet = vec![0x80, 98];
                    packet.extend((ms as u16).wrapping_add(sent.sequence).to_be_bytes());
                    packet.extend((frame as u32).wrapping_add(sent.offset).to_be_bytes());
                    packet.extend(sent.ssrc.to_be_bytes());
                    for frame in frame..frame + PACKET {
                        for channel in 0..2 {
                            packet.extend(&sample(frame, channel).to_be_bytes()[1..]);
                        }
                    }
                    let slot = later.entry((ms + sent.late, n)).or_default();
                    slot.push(packet);
                }
                for packet in later.remove(&(ms, n)).into_iter().flatten() {
                    let _ = socket.send_to(&packet, (Ipv4Addr::LOCALHOST, *port));
                }
            }
        }
    });
    Sending {
        stop,
        thread: Some(thread),
    }
}

struct Recorded {
    folder: Folder,
    whole: bool,
    said: Vec<String>,
    /// By stream, then channel.
    tracks: Vec<Vec<Vec<i32>>>,
    list: String,
}

/// Records what the streams send, for `seconds`.
fn recorded(name: &str, streams: &[Stream], seconds: u64) -> Recorded {
    recorded_with(name, streams, seconds, |_, _| {})
}

fn recorded_with(
    name: &str,
    streams: &[Stream],
    seconds: u64,
    each_poll: impl Fn(i64, &Common),
) -> Recorded {
    let clock = common();
    let found: Vec<Found> = streams.iter().map(|s| describe(s, port())).collect();
    let scripts = streams.iter().zip(&found);
    let scripts = scripts.map(|(s, f)| (s.script, f.stream.port)).collect();
    let mut tracks = Vec::new();
    for (index, found) in found.iter().enumerate() {
        let mut options = receive_options(RATE as u32);
        options.no_reports = true;
        options.stream_clock = !matches!(found.stream.ref_clock, RefClock::Ptp { .. });
        let session = ReceiveSession::start_with(
            ReceiveTarget::one(Ipv4Addr::LOCALHOST, &found.stream),
            ReceiveClock::Host(clock.clone()),
            options,
            found.described.clone(),
        )
        .unwrap();
        let name = found.stream.name.clone();
        tracks.push(Track::new(index, name, &found.stream, false, session));
    }
    let _sending = send(scripts, clock.clone());
    let folder = Folder::new(name);
    let line = Line::new(Some(clock.clone()), tracks.iter().map(|track| track.rate));
    let mut said = Vec::new();
    let began = local_now_ns();
    let whole = record(
        tracks,
        line,
        &folder.0,
        false,
        Some(seconds),
        &|| {
            each_poll((local_now_ns() - began) / 1_000_000, &clock);
            false
        },
        &mut |what| {
            if let Said::Event(line) = what {
                said.push(line);
            }
        },
    )
    .unwrap();
    let tracks = streams
        .iter()
        .map(|s| {
            (1..=2)
                .map(|ch| read(&folder.0.join(format!("{} ch{ch:02}.wav", s.name))).samples)
                .collect()
        })
        .collect();
    Recorded {
        list: std::fs::read_to_string(folder.0.join(LIST)).unwrap(),
        folder,
        whole,
        said,
        tracks,
    }
}

/// A WAV or RF64 file as a strict reader sees it.
struct Read {
    rf64: bool,
    channels: u16,
    /// 1: whole numbers; 3: floating point.
    tag: u16,
    bits: u16,
    /// The samples as the file has them.
    data: Vec<u8>,
    /// The same as numbers, if they are 24-bit.
    samples: Vec<i32>,
    /// What the `fact` chunk says.
    fact: Option<u64>,
    cues: Vec<u32>,
}

fn number(b: &[u8]) -> u64 {
    b.iter().rev().fold(0, |n, b| n << 8 | u64::from(*b))
}

fn read(path: &Path) -> Read {
    let b = std::fs::read(path).unwrap();
    let rf64 = &b[..4] == b"RF64";
    assert!(rf64 || &b[..4] == b"RIFF");
    assert_eq!(&b[8..12], b"WAVE");
    let riff = if rf64 {
        number(&b[20..28])
    } else {
        number(&b[4..8])
    } as usize;
    assert!(riff + 8 <= b.len(), "the header says no more than there is");
    let mut found = Read {
        rf64,
        channels: 0,
        tag: 0,
        bits: 0,
        data: Vec::new(),
        samples: Vec::new(),
        fact: None,
        cues: Vec::new(),
    };
    let mut at = 12;
    while at < riff + 8 {
        let mut size = number(&b[at + 4..at + 8]) as usize;
        if &b[at..at + 4] == b"data" && rf64 {
            size = number(&b[28..36]) as usize;
        }
        let body = &b[at + 8..at + 8 + size];
        match &b[at..at + 4] {
            b"fmt " => {
                found.channels = number(&body[2..4]) as u16;
                found.tag = number(&body[..2]) as u16;
                if found.tag == 0xFFFE {
                    assert_eq!(number(&body[18..20]), number(&body[14..16]));
                    assert_eq!(body[26..], *b"\0\0\0\0\x10\0\x80\0\0\xAA\0\x38\x9B\x71");
                    found.tag = number(&body[24..26]) as u16;
                }
                found.bits = number(&body[14..16]) as u16;
                let frame = found.channels * found.bits / 8;
                assert_eq!(number(&body[12..14]), u64::from(frame));
                let second = number(&body[4..8]) * u64::from(frame);
                assert_eq!(number(&body[8..12]), second);
            }
            b"data" => {
                found.data = body.to_vec();
                if found.bits == 24 {
                    let whole = |s: &[u8]| i32::from_le_bytes([0, s[0], s[1], s[2]]) >> 8;
                    found.samples = body.chunks(3).map(whole).collect();
                }
            }
            b"cue " => {
                found.cues = body[4..]
                    .chunks(24)
                    .map(|cue| number(&cue[20..24]) as u32)
                    .collect();
                assert_eq!(number(&body[..4]) as usize, found.cues.len());
            }
            b"fact" => found.fact = Some(number(body)),
            b"JUNK" | b"ds64" | b"LIST" => {}
            other => panic!("a chunk {other:?}"),
        }
        at += 8 + size + size % 2;
    }
    found
}

/// The frame of the clock position 0 of a track is, by its samples; each
/// sample that is not silence agrees. With the stretches of silence.
fn judged(tracks: &[Vec<i32>]) -> (i64, Vec<(usize, usize)>) {
    let mut first = None;
    let mut silent: Vec<(usize, usize)> = Vec::new();
    for (channel, track) in tracks.iter().enumerate() {
        for (n, value) in track.iter().enumerate() {
            if *value == 0 {
                if channel == 0 {
                    match silent.last_mut() {
                        Some(run) if run.0 + run.1 == n => run.1 += 1,
                        _ => silent.push((n, 1)),
                    }
                }
                continue;
            }
            // Which frame it is, counted in 22 bits.
            let frame = i64::from(*value & 0xFF_FFFF) >> 2;
            assert_eq!((*value >> 1) & 1, channel as i32);
            let begin = (frame - n as i64).rem_euclid(1 << 22);
            assert_eq!(*first.get_or_insert(begin), begin, "sample {n} moved");
        }
    }
    (first.expect("audio"), silent)
}

/// The gaps the list has of a stream, as (first sample, samples).
fn listed(list: &str, name: &str) -> Vec<(usize, usize)> {
    list.lines()
        .filter(|line| line.contains(&format!("\"{name}\"  silence of")))
        .map(|line| {
            let after = |words: &str| {
                let rest = line.split_once(words).unwrap().1;
                let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
                digits.parse().unwrap()
            };
            (after("from sample "), after("silence of "))
        })
        .collect()
}

const SCRIPTS: [Stream; 8] = [
    Stream {
        name: "plain",
        offset: Some(0),
        script: |_| Some(PLAIN),
    },
    Stream {
        name: "losses",
        offset: Some(0),
        script: |ms| (ms % 37 != 5).then_some(PLAIN),
    },
    Stream {
        name: "later",
        offset: Some(0),
        script: |ms| (ms > 5_000).then_some(PLAIN),
    },
    Stream {
        name: "pause",
        offset: Some(0),
        script: |ms| (!(4_000..5_700).contains(&ms)).then_some(PLAIN),
    },
    Stream {
        name: "restart",
        offset: Some(0),
        script: |ms| match ms {
            ..4_000 => Some(PLAIN),
            4_000..4_500 => None,
            _ => Some(Sent {
                ssrc: 8,
                sequence: 30_000,
                ..PLAIN
            }),
        },
    },
    Stream {
        name: "out of order",
        offset: Some(0),
        script: |ms| {
            Some(Sent {
                late: if ms % 50 == 0 { 300 } else { 0 },
                ..PLAIN
            })
        },
    },
    Stream {
        name: "burst",
        offset: Some(0),
        script: |ms| (!(4_200..4_231).contains(&ms)).then_some(PLAIN),
    },
    Stream {
        name: "offset",
        offset: Some(3_000_000_123),
        script: |_| {
            Some(Sent {
                offset: 3_000_000_123,
                ..PLAIN
            })
        },
    },
];

/// Eight streams of one clock, each with its own misfortune: every sample is
/// in the one place the clock gives it, and what is silence is listed to the
/// sample, and marked.
#[test]
fn every_sample_of_eight_streams_lies_where_the_clock_says() {
    let recorded = recorded("eight", &SCRIPTS, 6);
    let mut firsts = Vec::new();
    for (stream, tracks) in SCRIPTS.iter().zip(&recorded.tracks) {
        let name = stream.name;
        assert!(
            tracks.iter().all(|t| t.len() == 6 * RATE as usize),
            "{name}"
        );
        let (first, silent) = judged(tracks);
        firsts.push(first);
        assert_eq!(listed(&recorded.list, name), silent, "{name}");
        let marked = read(&recorded.folder.0.join(format!("{name} ch02.wav"))).cues;
        let begins: Vec<u32> = silent.iter().map(|run| run.0 as u32).collect();
        assert_eq!(marked, begins, "{name}");
        let packets: usize = silent.iter().map(|run| run.1 / 48).sum();
        match name {
            "plain" | "out of order" | "offset" => assert_eq!(silent, [], "{name}"),
            "losses" => assert!((100..200).contains(&silent.len()), "{silent:?}"),
            "pause" => assert_eq!((silent.len(), packets), (1, 1_700)),
            "burst" => assert_eq!((silent.len(), packets), (1, 31)),
            // The first packets of a new sender are not taken yet.
            "restart" => assert!((500..620).contains(&packets), "{silent:?}"),
            _ => assert_eq!((silent.len(), silent[0].0), (1, 0), "{name}"),
        }
    }
    assert!(firsts.iter().all(|first| *first == firsts[0]), "{firsts:?}");
    assert!(!recorded.whole);
    assert!(
        recorded.list.contains("\"plain\": no gaps"),
        "{}",
        recorded.list
    );
    let said = recorded.said.join("\n");
    assert!(
        said.contains("\"later\" is not heard yet: silence until it comes"),
        "{said}"
    );
    assert!(said.contains("\"later\" has begun"), "{said}");
    assert!(said.contains("\"pause\" is recorded again"), "{said}");
}

/// Streams with clocks of their own: placed by arrival, their samples one
/// after the other, and a sender that comes back with other timestamps goes
/// on in its place in time.
#[test]
fn streams_without_a_common_clock_are_lined_up_by_arrival() {
    const APART: [Stream; 3] = [
        Stream {
            name: "clocked",
            offset: Some(0),
            script: |_| Some(PLAIN),
        },
        Stream {
            name: "own",
            offset: None,
            script: |ms| {
                (ms % 401 != 0).then_some(Sent {
                    offset: 77_777_777,
                    ..PLAIN
                })
            },
        },
        Stream {
            name: "own restarts",
            offset: None,
            script: |ms| match ms {
                ..4_000 => Some(Sent { offset: 5, ..PLAIN }),
                4_000..4_300 => None,
                _ => Some(Sent {
                    offset: 2_000_000_000,
                    ssrc: 9,
                    ..PLAIN
                }),
            },
        },
    ];
    let recorded = recorded("apart", &APART, 7);
    let (first, _) = judged(&recorded.tracks[0]);
    for (stream, tracks) in APART.iter().zip(&recorded.tracks).skip(1) {
        // Each part between its sender's restarts is of one piece.
        let cut = match stream.name {
            "own" => vec![(0, tracks[0].len())],
            _ => {
                let gaps = listed(&recorded.list, stream.name);
                let gap = gaps.iter().max_by_key(|gap| gap.1).unwrap();
                assert!((280..450).contains(&(gap.1 / 48)), "{gaps:?}");
                vec![(0, gap.0), (gap.0, tracks[0].len())]
            }
        };
        for (from, to) in cut {
            let of_part: Vec<Vec<i32>> = tracks.iter().map(|t| t[from..to].to_vec()).collect();
            let (there, _) = judged(&of_part);
            let apart = there - from as i64 - first;
            assert!(
                apart.abs() < 48 * 5,
                "{} from {from}: {apart} samples",
                stream.name
            );
        }
    }
    let own: usize = listed(&recorded.list, "own").iter().map(|g| g.1).sum();
    assert_eq!(own, judged(&recorded.tracks[1]).1.iter().map(|g| g.1).sum());
}

/// Every fourth packet lost, another one in each stream: one of them is the
/// last of the recording. That gap is listed like the others, also when it is
/// given up a look before the recording closes: the look at the end is held up
/// here, so that looks follow between the two.
#[test]
fn a_gap_that_reaches_the_end_is_listed() {
    const fn fourth(name: &'static str, script: Script) -> Stream {
        Stream {
            name,
            offset: Some(0),
            script,
        }
    }
    const LOSSES: [Stream; 4] = [
        fourth("lost 0", |ms| (ms % 4 != 0).then_some(PLAIN)),
        fourth("lost 1", |ms| (ms % 4 != 1).then_some(PLAIN)),
        fourth("lost 2", |ms| (ms % 4 != 2).then_some(PLAIN)),
        fourth("lost 3", |ms| (ms % 4 != 3).then_some(PLAIN)),
    ];
    let began = std::cell::Cell::new(None);
    let held = std::cell::Cell::new(false);
    let recorded = recorded_with("end", &LOSSES, 2, |ms, _| {
        let first = began.get().unwrap_or(ms);
        began.set(Some(first));
        if ms - first >= 1_960 && !held.replace(true) {
            std::thread::sleep(Duration::from_millis(120));
        }
    });
    let mut at_the_end = 0;
    for (stream, tracks) in LOSSES.iter().zip(&recorded.tracks) {
        let (_, silent) = judged(tracks);
        assert_eq!(listed(&recorded.list, stream.name), silent);
        at_the_end += usize::from(silent.last().is_some_and(|g| g.0 + g.1 == tracks[0].len()));
    }
    assert!(at_the_end > 0);
}

/// A sender that restarts with timestamps that are off: its audio is where
/// they say, and how far they jumped against when its packets come is in the
/// list and a marker, where the new audio begins. One whose timestamps are
/// right after the restart has no such line.
#[test]
fn a_jump_of_the_timestamps_at_a_restart_is_noted() {
    const fn after(offset: i32) -> Sent {
        Sent {
            offset: offset as u32,
            ssrc: 8,
            sequence: 30_000,
            late: 0,
        }
    }
    macro_rules! restarts {
        ($name:literal, $clock:expr, $jump:expr) => {
            Stream {
                name: $name,
                offset: $clock,
                script: |ms| match ms {
                    ..4_000 => Some(PLAIN),
                    4_000..4_200 => None,
                    _ => Some(after($jump)),
                },
            }
        };
    }
    const STREAMS: [Stream; 8] = [
        restarts!("true", Some(0), 0),
        restarts!("5 later", Some(0), 240),
        restarts!("100 later", Some(0), 4_800),
        restarts!("100 earlier", Some(0), -4_800),
        restarts!("200 earlier", Some(0), -9_600),
        restarts!("own true", None, 0),
        restarts!("own 10 later", None, 480),
        // Too far for the network's doing: its packets say where it goes on.
        restarts!("own 100 later", None, 4_800),
    ];
    let recorded = recorded("jumps", &STREAMS, 6);
    let list = &recorded.list;
    for (stream, jump) in STREAMS
        .iter()
        .zip([0i64, 240, 4_800, -4_800, -9_600, 0, 480, 0])
    {
        let name = stream.name;
        let noted: Vec<&str> = list
            .lines()
            .filter(|line| line.contains(&format!("\"{name}\"  its sender restarted")))
            .collect();
        let file = read(&recorded.folder.0.join(format!("{name} ch01.wav")));
        let gaps = listed(list, name);
        if jump == 0 {
            assert!(noted.is_empty(), "{noted:?}");
            assert_eq!(file.cues.len(), gaps.len(), "{name}");
            continue;
        }
        assert_eq!(noted.len(), 1, "{name}: {list}");
        let after = |words: &str| {
            let rest = noted[0].split_once(words).unwrap().1;
            let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
            digits.parse::<i64>().unwrap()
        };
        let far = after("(");
        assert!((far - jump.abs()).abs() <= 96, "{}", noted[0]);
        let way = if jump > 0 { "later" } else { "earlier" };
        assert!(noted[0].contains(way), "{}", noted[0]);
        let at = after("from sample ");
        assert!(file.cues.contains(&(at as u32)), "{name}: {:?}", file.cues);
        assert_eq!(file.cues.len(), gaps.len() + 1, "{name}");
        // From there on it is the new sender's, all of it by its timestamps.
        let from: Vec<Vec<i32>> = recorded.tracks
            [STREAMS.iter().position(|s| s.name == name).unwrap()]
        .iter()
        .map(|t| t[at as usize..].to_vec())
        .collect();
        let before: Vec<Vec<i32>> = recorded.tracks[0]
            .iter()
            .map(|t| t[..48_000].to_vec())
            .collect();
        assert_ne!(from[0][0], 0, "{name}: the marker is where it begins");
        if stream.offset.is_some() {
            let moved = judged(&from).0 - at - judged(&before).0;
            assert_eq!(
                moved.rem_euclid(1 << 22),
                (-jump).rem_euclid(1 << 22),
                "{name}"
            );
        }
    }
}

/// A stream with a clock of its own whose timestamps jump by 15 ms five
/// times, each noted, and that then restarts with quite other ones, without a
/// pause: what is recorded is not written over, and how late the new audio
/// lies is noted.
///
/// The restarts are 1.7 s apart: the recorder takes 1 s to find a stream's
/// place again, and what was sent between two restarts in less is lost.
///
/// On a machine so busy that the recorder had not yet taken the last 75 ms
/// when the stream restarted, there is nothing to write over and no note of
/// it: then it is tried again.
#[test]
fn a_restart_that_would_write_over_what_is_recorded_goes_on_behind_it() {
    const STREAMS: [Stream; 1] = [Stream {
        name: "own",
        offset: None,
        script: |ms| {
            let offset = match ms {
                ..2_500 => 0,
                2_500..4_200 => 720,
                4_200..5_900 => 1_440,
                5_900..7_600 => 2_160,
                7_600..9_300 => 2_880,
                9_300..11_000 => 3_600,
                _ => 2_000_000_000,
            };
            Some(Sent { offset, ..PLAIN })
        },
    }];
    fn noted(list: &str) -> Vec<&str> {
        let lines = list.lines();
        lines.filter(|l| l.contains("sender restarted: ")).collect()
    }
    let mut tries = ["behind", "behind-2", "behind-3"].iter();
    let recorded = loop {
        let name = tries.next().expect("too busy three times");
        let recorded = recorded(name, &STREAMS, 12);
        if noted(&recorded.list).len() == 6 {
            break recorded;
        }
        eprintln!("{name}: {}", recorded.list);
    };
    let list = &recorded.list;
    let noted = noted(list);
    for line in &noted[..5] {
        assert!(line.contains("later than before"), "{list}");
    }
    assert!(noted[5].contains("later than its packets came"), "{list}");
    let far = noted[5].split_once('(').unwrap().1;
    let far: i64 = far.split_once(' ').unwrap().0.parse().unwrap();
    // Less by what of the old sender's last audio was not taken yet.
    assert!((97..=3_600 + 96).contains(&far), "{list}");
    // The new audio is there from its first packet on, but for what was taken
    // to be the old sender's still.
    let at = noted[5].split_once("from sample ").unwrap().1;
    let at: usize = at.split_once(' ').unwrap().0.parse().unwrap();
    let cut = |from: usize, to: usize| -> Vec<Vec<i32>> {
        let tracks = &recorded.tracks[0];
        tracks.iter().map(|t| t[from..to].to_vec()).collect()
    };
    let new = judged(&cut(at, 12 * RATE as usize));
    let old = judged(&cut(at - 4_800, at));
    assert_eq!((new.1.len(), old.1.len()), (0, 0), "{list}");
    let lost = new.0 - (old.0 + 4_800);
    assert!((0..=3_600).contains(&lost), "{lost}: {list}");
}

/// The clock set by an hour in the middle, either way: the tracks neither
/// jump nor end by it, and a stream with a clock of its own has no gap.
#[test]
fn a_clock_that_is_set_moves_no_track() {
    const STREAMS: [Stream; 2] = [
        Stream {
            name: "clocked",
            offset: Some(0),
            script: |_| Some(PLAIN),
        },
        Stream {
            name: "own",
            offset: None,
            script: |_| {
                Some(Sent {
                    offset: 99,
                    ..PLAIN
                })
            },
        },
    ];
    for (name, step) in [("set-on", 3_600), ("set-back", -3_600)] {
        let set = AtomicBool::new(false);
        let recorded = recorded_with(name, &STREAMS, 4, |ms, clock| {
            if ms > 3_000 && !set.swap(true, Ordering::Relaxed) {
                let mut model = clock.0.lock().unwrap();
                let now = local_now_ns();
                *model = ClockModel::fixed(now, model.ptp_ns(now) + step * 1_000_000_000);
            }
        });
        let own = &recorded.tracks[1];
        assert_eq!(own[0].len(), 4 * RATE as usize);
        assert_eq!(judged(own).1, [], "{name}");
        // Its timestamps are the old time's: silence, not another place.
        assert_eq!(judged(&recorded.tracks[0]).1.len(), 1, "{name}");
        let said = recorded.said.join("\n");
        assert!(said.contains("the common clock was set by"), "{said}");
    }
}

/// A disk for one stream, two channels.
fn small_disk(folder: &Folder, most: u64) -> (Disk, Vec<PathBuf>) {
    let paths: Vec<PathBuf> = track_files("s", 2, false)
        .iter()
        .map(|file| folder.0.join(file))
        .collect();
    let files = StreamFiles {
        name: "s".into(),
        rate: 48_000,
        channels: 2,
        float: false,
        one_file: false,
        paths: paths.clone(),
    };
    let disk = Disk::start(&folder.0, vec![files], &folder.0.join(LIST), most).unwrap();
    (disk, paths)
}

fn block(at: u64) -> Message {
    Message::Audio {
        stream: 0,
        at,
        frames: 2,
        samples: vec![1, 0, 0, 2, 0, 0, 3, 0, 0, 4, 0, 0],
    }
}

/// Over the 4 GiB a WAV file can say, reached through a hole in the file:
/// RF64 with true lengths, while it runs and at the end.
#[cfg(unix)]
#[test]
fn a_track_over_4_gib_becomes_rf64() {
    use std::os::unix::fs::{FileExt, MetadataExt};
    let folder = Folder::new("large");
    let (disk, paths) = small_disk(&folder, 1 << 20);
    let header = |path: &Path| {
        let mut b = [0u8; 80];
        let file = std::fs::File::open(path).unwrap();
        file.read_exact_at(&mut b, 0).unwrap();
        b
    };
    let border = (1u64 << 32) / 3;
    assert!(disk.give(block(border - 1000)));
    let wait = |sign: &[u8]| {
        let until = local_now_ns() + 20_000_000_000;
        while &header(&paths[1])[..4] != sign || number(&header(&paths[1])[76..80]) == 0 {
            assert!(local_now_ns() < until, "no header");
            std::thread::sleep(Duration::from_millis(20));
        }
        header(&paths[1])
    };
    let small = wait(b"RIFF");
    assert_eq!(number(&small[76..80]), ((border - 998) & !1) * 3);
    assert!(disk.give(block(border + 1000)));
    let large = wait(b"RF64");
    assert_eq!(&large[12..16], b"ds64");
    assert_eq!(number(&large[36..44]), (border + 1002) & !1);
    let gap = Gap {
        at: 5,
        frames: 7,
        why: Why::Missing,
    };
    disk.give(Message::Gap { stream: 0, gap });
    let end = disk.finish(&[border + 2001], |_| String::new());
    assert!(end.errors.is_empty(), "{:?}", end.errors);
    let large = header(&paths[1]);
    let data = (border + 2001) * 3;
    let length = std::fs::metadata(&paths[1]).unwrap();
    assert_eq!(number(&large[4..8]), u64::from(u32::MAX));
    assert_eq!(number(&large[20..28]), length.size() - 8);
    assert_eq!(number(&large[28..36]), data);
    assert_eq!(number(&large[36..44]), border + 2001);
    assert_eq!(number(&large[76..80]), u64::from(u32::MAX));
    let file = std::fs::File::open(&paths[1]).unwrap();
    let mut b = [0u8; 6];
    file.read_exact_at(&mut b, 80 + (border + 1000) * 3)
        .unwrap();
    assert_eq!(b, [3, 0, 0, 4, 0, 0]);
    let mut b = [0u8; 4];
    file.read_exact_at(&mut b, 80 + data + data % 2).unwrap();
    assert_eq!(&b, b"cue ");
    // The hole costs nothing (17 MB on macOS, which keeps holes in large pieces).
    assert!(length.blocks() * 512 < 1 << 26, "{}", length.blocks());
}

/// A disk that does not come back: whoever records is refused at once, and
/// what is kept has a bound.
#[test]
fn a_disk_that_hangs_holds_nobody_up() {
    let folder = Folder::new("hangs");
    let (disk, paths) = small_disk(&folder, 1200);
    disk.hold.store(true, Ordering::Relaxed);
    std::thread::sleep(Duration::from_millis(600));
    let began = local_now_ns();
    let taken = (0..1000).filter(|n| disk.give(block(n * 2))).count();
    assert!(local_now_ns() - began < 100_000_000);
    assert!((100..=101).contains(&taken), "{taken}");
    disk.hold.store(false, Ordering::Relaxed);
    let end = disk.finish(&[2000], |_| String::new());
    assert!(end.errors.is_empty() && !end.failed);
    let file = read(&paths[0]);
    assert_eq!((file.rf64, file.channels), (false, 1));
    let samples = file.samples;
    assert_eq!(samples.len(), 2000);
    assert_eq!(samples[..4], [1, 2, 1, 2]);
    assert_eq!(samples[210..], [0; 1790]);
}

/// What the disk does not take of the last seconds, still queued when the
/// recording ends, is in the verdict and in the list.
#[cfg(unix)]
#[test]
fn what_the_disk_refuses_at_the_very_end_is_said() {
    let folder = Folder::new("refused");
    let (disk, paths) = small_disk(&folder, 1 << 20);
    disk.hold.store(true, Ordering::Relaxed);
    std::thread::sleep(Duration::from_millis(600));
    assert!(disk.give(block(0)));
    // (Past what any file can hold: refused as by a full disk.)
    assert!(disk.give(block(4_000_000_000_000_000_000)));
    assert!(disk.give(block(2)));
    assert_eq!(disk.refused(), 0, "not written yet");
    disk.hold.store(false, Ordering::Relaxed);
    let end = disk.finish(&[4], |refused| format!("refused {refused}"));
    assert!(end.failed && end.errors.is_empty(), "{:?}", end.errors);
    assert_eq!(end.refused, 2);
    let said = end.said.join("\n");
    assert!(said.contains("is not being written"), "{said}");
    let list = std::fs::read_to_string(folder.0.join(LIST)).unwrap();
    assert!(
        list.contains("refused 2") && list.contains("is not being written"),
        "{list}"
    );
    assert_eq!(read(&paths[0]).samples, [1, 2, 1, 2]);
}

#[test]
fn nothing_is_overwritten() {
    let folder = Folder::new("takes");
    let first = folder.0.join("show");
    assert_eq!(folder_of(&first), first);
    assert_eq!(folder_of(&first), first, "empty still");
    std::fs::write(first.join("s ch02.wav"), b"mine").unwrap();
    assert_eq!(folder_of(&first), first.join("take-2"));
    assert_eq!(folder_of(&first), first.join("take-3"));
    // And should two get to one folder: the files are never opened over.
    let files = StreamFiles {
        name: "s".into(),
        rate: 48_000,
        channels: 2,
        float: false,
        one_file: false,
        paths: vec![first.join("s ch01.wav"), first.join("s ch02.wav")],
    };
    assert!(Disk::start(&first, vec![files], &first.join(LIST), 1000).is_err());
    assert_eq!(std::fs::read(first.join("s ch02.wav")).unwrap(), b"mine");
    assert!(!first.join("s ch01.wav").exists());
}

fn folder_of(dir: &Path) -> PathBuf {
    folder(dir).unwrap()
}

#[test]
fn names_from_the_network_are_safe_as_files() {
    for (name, file) in [
        ("Stage left", "Stage left"),
        ("../../etc/passwd", "_._.._etc_passwd"),
        (".hidden", "_hidden"),
        ("-rf", "_rf"),
        (
            "a:b*c?\u{1b}[31m\n",
            "a_b_c__[31m".replace('[', "_").as_str(),
        ),
        ("con", "_con"),
        ("COM1.x", "_COM1.x"),
        ("Комната 1", "Комната 1"),
        ("  ", "_"),
        ("ends. . ", "ends"),
    ] {
        assert_eq!(file_part(name), file, "{name}");
    }
    assert!(file_part(&"ж".repeat(500)).len() <= 121);
    let names = stream_names(&["A", "a", "a (2)", "B"]);
    assert_eq!(names, ["A", "a (2)", "a (2) (2)", "B"]);
    assert_eq!(track_files("x", 2, false), ["x ch01.wav", "x ch02.wav"]);
    assert_eq!(track_files("x", 128, false)[4], "x ch005.wav");
    assert_eq!(track_files("x", 9, true), ["x.wav"]);
    assert_eq!(at_text(48_000 * 3_725 + 24, 48_000), "1:02:05.000");
    let day = Duration::from_secs(1_798_416_000 + 3_661);
    assert_eq!(
        utc_text(SystemTime::UNIX_EPOCH + day),
        "2026-12-28 01:01:01 UTC"
    );
}

#[test]
fn a_header_of_many_channels_reads_as_pcm() {
    static HEADER: OnceLock<Vec<u8>> = OnceLock::new();
    let shape = Shape::new(8, 96_000, false).unwrap();
    let b = HEADER.get_or_init(|| shape.header(10, 0));
    assert_eq!(b.len() as u64, shape.samples_at());
    assert_eq!(number(&b[4..8]) as usize, b.len() - 8 + 240);
    assert_eq!(&b[b.len() - 8..b.len() - 4], b"data");
    assert_eq!(number(&b[b.len() - 4..]), 240);
    assert!(Shape::new(0, 48_000, false).is_none());
    assert!(Shape::new(30_000, 48_000, false).is_none());
}

#[test]
fn a_float_file_over_4_gib_says_so_in_every_place() {
    let shape = Shape::new(1, 48_000, true).unwrap();
    let frames = 1u64 << 31;
    let b = shape.header(frames, 0);
    assert_eq!(b.len() as u64, shape.samples_at());
    assert_eq!((&b[..4], &b[12..16]), (&b"RF64"[..], &b"ds64"[..]));
    assert_eq!(number(&b[20..28]), b.len() as u64 - 8 + frames * 4);
    assert_eq!(number(&b[28..36]), frames * 4);
    assert_eq!(number(&b[36..44]), frames);
    assert_eq!(
        (number(&b[48 + 8..48 + 10]), number(&b[48 + 22..48 + 24])),
        (3, 32)
    );
    assert_eq!(&b[74..78], b"fact");
    assert_eq!(number(&b[82..86]), u64::from(u32::MAX));
    assert_eq!(number(&b[90..94]), u64::from(u32::MAX));
}

#[test]
fn tracks_of_different_rates_begin_at_the_same_instant() {
    let mut line = Line::new(None, [48_000, 44_100, 96_000].into_iter());
    let (time, _) = line.time(1_234_567_890_123);
    line.begin(time);
    let instant = |rate: u32| line.first(rate) as f64 / f64::from(rate);
    assert_eq!(line.unit(), 300);
    assert!((instant(48_000) - instant(44_100)).abs() < 1e-9);
    assert!((instant(48_000) - instant(96_000)).abs() < 1e-9);
    assert_eq!(line.frames(44_100, line.units_for(44_100, 148)), 294);
}

#[test]
fn the_quickest_packet_gives_a_stream_its_place() {
    let mut arrival = Arrival::default();
    // The stream's timestamps are 1000 ahead of the line's frames, and wrap;
    // packets are up to 9 ms late.
    for n in 0..60i64 {
        let frame = (1i64 << 32) - 1400 + n * 960;
        let late = (n * 7 % 10) * 48;
        let newest = (frame + 1000 - late) as u32;
        assert_eq!(arrival.offset(n * 20_000_000), (n >= 50).then_some(1000));
        arrival.heard(newest, frame, n * 20_000_000);
    }
}

#[test]
fn silences_that_touch_are_one_gap() {
    let mut silences = Silences::default();
    let gap = |at, frames, why| Gap { at, frames, why };
    assert_eq!(silences.silent(gap(0, 10, Why::Missing)), None);
    assert_eq!(silences.silent(gap(10, 5, Why::Missing)), None);
    let whole = gap(0, 15, Why::Missing);
    assert_eq!(silences.silent(gap(15, 5, Why::Held)), Some(whole));
    assert_eq!(silences.close(), Some(gap(15, 5, Why::Held)));
}
