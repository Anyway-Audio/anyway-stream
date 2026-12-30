// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! What a stream's description says its media clock is, acted on by a
//! receiving session, through real sockets on the loopback interface only:
//!
//! * `mediaclk:sender` (ST 2110-10 clause 8.3): the stream's timestamps are
//!   not tied to PTP, so it is played from its packets' arrival, whatever
//!   offset or reference clock the description gives, bit for bit and at a
//!   bounded delay;
//! * `mediaclk:direct=`: played by PTP at the offset, as before;
//! * a description read again (over RTSP, from a server on loopback) that
//!   changes one to the other, after a sender restart: re-anchored the
//!   other way;
//! * a stream sent to a unicast address (ST 2110-10 clause 6.5 allows
//!   unicast), received through the same path from a description naming
//!   that address.
//!
//! The "PTP" clock here is this machine's own clock, as the sender's is:
//! what is tested is the arithmetic on it, not PTP.

#[path = "../src/env_alias.rs"]
mod env_alias;

/// The library has it with `test-hooks` only, and CI runs this test without.
#[allow(dead_code)]
#[path = "../src/judged.rs"]
mod judged;

use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, TcpListener, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyway_stream::anchor::ReceiveEvent;
use anyway_stream::clock::{ClockModel, MediaClock};
use anyway_stream::media_clock::MediaClockKind;
use anyway_stream::net::{self, local_now_ns};
use anyway_stream::proto::pcm::Encoding;
use anyway_stream::proto::ptp::ClockIdentity;
use anyway_stream::proto::rtp::RtpHeader;
use anyway_stream::proto::sdp::{RefClock, Sdp, StreamInfo};
use anyway_stream::receive_session::{
    Health, ReceiveClock, ReceiveOptions, ReceiveSession, ReceiveTarget, StreamDescription, Timing,
    Why,
};
use anyway_stream::redescribe::DescriptionSource;
use anyway_stream::stream_clock::SharedStreamClock;

const RATE: u32 = 48_000;
const CHANNELS: usize = 2;
const PACKET: u32 = 48;
const MS: i64 = 1_000_000;
/// A media clock offset far from 0: half a day of timestamps away.
const FAR: u32 = 0x7d00_0000;

/// Whether multicast works on loopback; when it does not, a test that
/// needs it is skipped, unless `ANYWAY_STREAM_TEST_INTERFACE` is set (as CI
/// sets it), and then it fails.
fn loopback_multicast() -> bool {
    static WORKS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let works = *WORKS.get_or_init(|| {
        let group = Ipv4Addr::new(239, 69, 246, 250);
        let Ok(listener) = net::open_receiver(group, 0, Ipv4Addr::LOCALHOST, true) else {
            return false;
        };
        let Ok(port) = listener.local_addr().map(|a| a.port()) else {
            return false;
        };
        let Ok(sender) = net::open_sender(Ipv4Addr::LOCALHOST, 1, 0) else {
            return false;
        };
        let until = Instant::now() + Duration::from_secs(1);
        let mut buf = [0u8; 16];
        while Instant::now() < until {
            let _ = sender.send_to(b"probe", (group, port));
            if listener.recv(&mut buf).is_ok_and(|n| n == 5) {
                return true;
            }
        }
        false
    });
    if !works {
        assert!(
            env_alias::var_os("ANYWAY_STREAM_TEST_INTERFACE").is_none(),
            "multicast does not work on loopback"
        );
        eprintln!("skipped: multicast does not work on loopback");
    }
    works
}

/// The sample of channel `c` for the frame at RTP timestamp `t`: odd, so
/// never silence, and unlike every other frame and channel nearby.
fn pattern(t: u32, c: usize) -> i32 {
    let k = (t as i64 + c as i64 * 1_000_003).rem_euclid(4_000_000);
    (2 * k + 1 - 4_000_000) as i32
}

/// "PTP" for these tests: this machine's own clock, which the sender
/// stamps by too.
fn local_clock() -> Arc<SharedStreamClock> {
    let clock = Arc::new(SharedStreamClock::new());
    clock.publish(Some(ClockModel::fixed(0, 0)));
    clock
}

/// The frame "PTP" time is at now.
fn frame_now() -> i64 {
    MediaClock {
        sample_rate: RATE,
        offset: 0,
    }
    .frame(local_now_ns())
}

/// What a sender stamps its packets with, changed at a restart.
#[derive(Clone, Copy)]
struct Stamping {
    /// The RTP timestamp at the clock's epoch: the media clock offset.
    offset: u32,
    ssrc: u32,
    sequence: u16,
}

/// Sends L24 stereo 1 ms packets of [`pattern`] to `to` in real time, from
/// `from`, each stamped `offset` plus the frame "PTP" time had at its
/// first sample, and sent when its last is due.
struct Sender {
    stamping: Arc<Mutex<Stamping>>,
    quiet_until: Arc<Mutex<i64>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Sender {
    fn start(socket: UdpSocket, to: (Ipv4Addr, u16), offset: u32) -> Sender {
        let stamping = Arc::new(Mutex::new(Stamping {
            offset,
            ssrc: 0x5eed_0001,
            sequence: 1000,
        }));
        let quiet_until = Arc::new(Mutex::new(0i64));
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let (stamping, quiet_until, stop) =
                (stamping.clone(), quiet_until.clone(), stop.clone());
            std::thread::spawn(move || {
                let media = MediaClock {
                    sample_rate: RATE,
                    offset: 0,
                };
                let mut frame = frame_now() / PACKET as i64 * PACKET as i64;
                let mut packet = vec![0u8; 12 + PACKET as usize * CHANNELS * 3];
                while !stop.load(Ordering::Relaxed) {
                    let due = media.ptp_ns(frame + PACKET as i64);
                    net::sleep_until(due);
                    let quiet = local_now_ns() < *quiet_until.lock().unwrap();
                    let mut stamp = stamping.lock().unwrap();
                    let timestamp = (frame as u32).wrapping_add(stamp.offset);
                    if !quiet {
                        RtpHeader {
                            marker: false,
                            payload_type: 97,
                            sequence: stamp.sequence,
                            timestamp,
                            ssrc: stamp.ssrc,
                        }
                        .write(&mut packet);
                        for (i, sample) in
                            packet[12..].as_chunks_mut::<3>().0.iter_mut().enumerate()
                        {
                            let t = timestamp.wrapping_add((i / CHANNELS) as u32);
                            let value = pattern(t, i % CHANNELS).to_be_bytes();
                            sample.copy_from_slice(&value[1..]);
                        }
                        let _ = socket.send_to(&packet, to);
                        stamp.sequence = stamp.sequence.wrapping_add(1);
                    }
                    drop(stamp);
                    frame += PACKET as i64;
                }
            })
        };
        Sender {
            stamping,
            quiet_until,
            stop,
            thread: Some(thread),
        }
    }

    /// Restarts: quiet for 100 ms, then a new SSRC, sequence and offset.
    fn restart(&self, offset: u32) {
        *self.quiet_until.lock().unwrap() = local_now_ns() + 100 * MS;
        let mut stamp = self.stamping.lock().unwrap();
        stamp.offset = offset;
        stamp.ssrc = stamp.ssrc.wrapping_add(0x1111);
        stamp.sequence = stamp.sequence.wrapping_add(20_000);
    }
}

impl Drop for Sender {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn multicast_sender(group: Ipv4Addr, port: u16, offset: u32) -> Sender {
    let socket = net::open_sender(Ipv4Addr::LOCALHOST, 0, 0).expect("a sender socket");
    Sender::start(socket, (group, port), offset)
}

/// A stream as a description gives it, naming a PTP grandmaster.
fn stream(name: &str, destination: Ipv4Addr, port: u16, offset: Option<u32>) -> StreamInfo {
    StreamInfo {
        name: name.to_string(),
        origin: Ipv4Addr::LOCALHOST,
        session_id: 4242,
        session_version: 1,
        destination,
        port,
        ttl: 0,
        payload_type: 97,
        encoding: Encoding::L24,
        sample_rate: RATE,
        channels: CHANNELS as u16,
        frames_per_packet: PACKET,
        ref_clock: RefClock::Ptp {
            grandmaster: ClockIdentity([0x00, 0x11, 0x22, 0xff, 0xfe, 0x33, 0x44, 0x55]),
            domain: 0,
        },
        media_clock_offset: offset,
        source: None,
    }
}

/// Its description as a sender with its own media clock writes it.
fn sender_clocked_sdp(stream: &StreamInfo) -> String {
    let mut plain = stream.clone();
    plain.media_clock_offset = None;
    plain.to_sdp() + "a=mediaclk:sender\r\n"
}

/// Waits until `done`, or 10 s.
fn wait_for(mut done: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if done() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    done()
}

/// How far behind where the clock says the stream is the audio checked by
/// [`played`] ends: 10 ms.
const CHECKED_BEHIND: u32 = RATE / 100;

/// How a session plays its stream now: the frames its newest audio is
/// ahead of where its clock and offset say the stream is (what a playout
/// reads, less its link offset), after checking that the 100 ms before
/// that point, 10 ms behind it, is the pattern sent, bit for bit (a frame
/// lost on a busy loopback may be silent, no more than the loss counted).
///
/// The 10 ms take the newest packet stored to be no older than that, and
/// on GitHub's macOS runners it was now and then 12 to 133 ms old (577 to
/// 6,385 frames), in every test here, every frame up to it exact and none
/// lost: the sender's or the receive thread descheduled for a moment. In
/// one look that is not told from a clock that puts the stream's time too
/// far on (the ring is addressed by timestamp, so either reads frames not
/// yet stored); what tells them apart is that a stall passes and a wrong
/// clock does not. So newest audio more than those 10 ms behind is looked
/// at again, every 10 ms for up to a second (the clock read afresh each
/// time: a stream timed from its packets has its model published anew on
/// every packet), and then judged by the same 10 ms as ever.
fn played(session: &ReceiveSession) -> i32 {
    let mut reader = session.reader();
    let mut looks = 0;
    let (now, ahead) = loop {
        let model = session.clock().clock().expect("the clock has a time");
        let now = session.media().timestamp_at(model.ptp_ns(local_now_ns()));
        let head = reader.head().expect("audio arrived");
        let ahead = head.wrapping_sub(now) as i32;
        looks += 1;
        if ahead >= -(CHECKED_BEHIND as i32) || looks == 100 {
            break (now, ahead);
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let window = RATE as usize / 10;
    let from = now.wrapping_sub(CHECKED_BEHIND + window as u32);
    let mut audio = vec![0f32; window * CHANNELS];
    reader.read(from, &mut audio);
    let mut silent = 0u64;
    for (i, frame) in audio.as_chunks::<CHANNELS>().0.iter().enumerate() {
        let t = from.wrapping_add(i as u32);
        let want: Vec<f32> = (0..CHANNELS)
            .map(|c| pattern(t, c) as f32 / 8_388_608.0)
            .collect();
        if frame.as_slice() == want.as_slice() {
            continue;
        }
        assert!(
            frame.iter().all(|s| *s == 0.0),
            "frame at {t} is {frame:?}, not {want:?} (newest {ahead} frames ahead)"
        );
        silent += 1;
    }
    let lost = session.counts().lost;
    assert!(
        silent <= lost * PACKET as u64,
        "{silent} frames silent with {lost} packets lost (newest {ahead} frames ahead)"
    );
    ahead
}

/// Within 100 ms: a delay a playout's link offset covers. Timestamps read
/// with an offset that is not theirs are hours out.
fn bounded(ahead: i32) -> bool {
    ahead.unsigned_abs() < RATE / 10
}

fn events(session: &ReceiveSession, cursor: &mut u64, seen: &mut Vec<ReceiveEvent>) {
    seen.extend(session.events(cursor));
}

#[test]
fn a_sender_clocked_stream_plays_from_its_packets_whatever_offset_it_gives() {
    judged::judged(|| {
        if !loopback_multicast() {
            return;
        }
        // An absent offset, and one that is deliberately wrong: neither is
        // used, though the description names a PTP clock and one is given.
        for (n, given) in [None, Some(12_345u32)].into_iter().enumerate() {
            let group = Ipv4Addr::new(239, 69, 246, 1 + n as u8);
            let port = 5104 + 2 * n as u16;
            let _sender = multicast_sender(group, port, FAR);
            let info = stream("sender clocked", group, port, given);
            let sdp = Sdp::parse(&sender_clocked_sdp(&info)).unwrap();
            let described = sdp.streams().remove(0);
            let kind = MediaClockKind::of(&sdp, &described);
            assert_eq!(kind, MediaClockKind::Sender);
            let mut described = described;
            described.media_clock_offset = given;
            let session = ReceiveSession::start_with(
                ReceiveTarget::one(Ipv4Addr::LOCALHOST, &described),
                ReceiveClock::Host(local_clock()),
                ReceiveOptions::default(),
                StreamDescription::of(&described)
                    .media_clock(kind.clone())
                    .read_again_from(DescriptionSource::Fixed),
            )
            .expect("the receiver starts");
            let why = Why::SenderMediaClock;
            assert_eq!(session.timing(), &Timing::Stream { why });
            assert!(why.to_string().contains("mediaclk:sender"), "{why}");
            assert_eq!(session.media().offset, 0);
            assert!(wait_for(|| session.counts().packets > 500));
            let ahead = played(&session);
            assert!(bounded(ahead), "{given:?}: newest {ahead} frames ahead");
            assert_eq!(session.timing_now(), Timing::Stream { why });
            assert_eq!(session.health(), Health::Running);
        }
    });
}

/// A `mediaclk` form this receiver does not know: no offset can be
/// trusted, so it is played from its packets as a sender-clocked one is,
/// not held for ever at offset 0.
#[test]
fn a_stream_whose_media_clock_is_not_known_plays_from_its_packets() {
    judged::judged(|| {
        if !loopback_multicast() {
            return;
        }
        let (group, port) = (Ipv4Addr::new(239, 69, 246, 9), 5124);
        let _sender = multicast_sender(group, port, FAR);
        let mut info = stream("unknown clock", group, port, None);
        info.media_clock_offset = None;
        let text = info.to_sdp() + "a=mediaclk:IEEE1588-2019=x\r\n";
        let sdp = Sdp::parse(&text).unwrap();
        let described = sdp.streams().remove(0);
        let kind = MediaClockKind::of(&sdp, &described);
        assert!(matches!(kind, MediaClockKind::Other(_)), "{kind:?}");
        let session = ReceiveSession::start_with(
            ReceiveTarget::one(Ipv4Addr::LOCALHOST, &described),
            ReceiveClock::Host(local_clock()),
            ReceiveOptions::default(),
            StreamDescription::of(&described).media_clock(kind),
        )
        .expect("the receiver starts");
        let why = Why::OtherMediaClock;
        assert_eq!(session.timing(), &Timing::Stream { why });
        assert!(wait_for(|| session.counts().packets > 500));
        let ahead = played(&session);
        assert!(bounded(ahead), "newest {ahead} frames ahead");
        assert!(session.anchor().read().playing);
    });
}

#[test]
fn a_direct_stream_is_still_played_by_ptp_at_its_offset() {
    judged::judged(|| {
        if !loopback_multicast() {
            return;
        }
        let group = Ipv4Addr::new(239, 69, 246, 11);
        let port = 5120;
        let _sender = multicast_sender(group, port, FAR);
        let text = stream("direct", group, port, Some(FAR)).to_sdp();
        assert!(text.contains(&format!("a=mediaclk:direct={FAR}")));
        let sdp = Sdp::parse(&text).unwrap();
        let described = sdp.streams().remove(0);
        let kind = MediaClockKind::of(&sdp, &described);
        assert_eq!(kind, MediaClockKind::Direct { offset: FAR });
        let session = ReceiveSession::start_with(
            ReceiveTarget::one(Ipv4Addr::LOCALHOST, &described),
            ReceiveClock::Host(local_clock()),
            ReceiveOptions::default(),
            StreamDescription::of(&described)
                .media_clock(kind.clone())
                .read_again_from(DescriptionSource::Fixed),
        )
        .expect("the receiver starts");
        assert_eq!(session.timing(), &Timing::Ptp);
        assert_eq!(session.media().offset, FAR);
        assert!(wait_for(|| session.counts().packets > 500));
        let ahead = played(&session);
        assert!(bounded(ahead), "newest {ahead} frames ahead");

        // The same stream described with a wrong offset: read against PTP
        // with it, as before, its timestamps are impossible and it is held.
        let wrong = ReceiveSession::start_with(
            ReceiveTarget::one(Ipv4Addr::LOCALHOST, &stream("direct", group, port, Some(0))),
            ReceiveClock::Host(local_clock()),
            ReceiveOptions::default(),
            StreamDescription::of(&stream("direct", group, port, Some(0)))
                .media_clock(MediaClockKind::Direct { offset: 0 }.clone())
                .read_again_from(DescriptionSource::Fixed),
        )
        .expect("the receiver starts");
        assert_eq!(wrong.timing(), &Timing::Ptp);
        assert!(wait_for(|| !wrong.anchor().read().playing));
    });
}

/// An RTSP server on loopback that answers every DESCRIBE with what
/// `answer` holds then.
fn rtsp_server(answer: Arc<Mutex<String>>) -> String {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut request = Vec::new();
            let mut byte = [0u8; 1];
            while !request.ends_with(b"\r\n\r\n") {
                if stream.read_exact(&mut byte).is_err() {
                    break;
                }
                request.push(byte[0]);
            }
            let sdp = answer.lock().unwrap().clone();
            let reply = format!(
                "RTSP/1.0 200 OK\r\nCSeq: 1\r\nContent-Type: application/sdp\r\n\
                 Content-Length: {}\r\n\r\n{sdp}",
                sdp.len()
            );
            let _ = stream.write_all(reply.as_bytes());
        }
    });
    format!("rtsp://127.0.0.1:{port}/by-name/S")
}

#[test]
fn a_restart_announced_sender_clocked_is_reanchored_on_arrival() {
    judged::judged(|| {
        if !loopback_multicast() {
            return;
        }
        let group = Ipv4Addr::new(239, 69, 246, 21);
        let port = 5130;
        let first = stream("retimed", group, port, Some(1_000));
        let answer = Arc::new(Mutex::new(first.to_sdp()));
        let url = rtsp_server(answer.clone());
        let sender = multicast_sender(group, port, 1_000);
        let session = ReceiveSession::start_with(
            ReceiveTarget::one(Ipv4Addr::LOCALHOST, &first),
            ReceiveClock::Host(local_clock()),
            ReceiveOptions::default(),
            StreamDescription::of(&first)
                .media_clock(MediaClockKind::Direct { offset: 1_000 }.clone())
                .read_again_from(DescriptionSource::Rtsp { url }),
        )
        .expect("the receiver starts");
        assert_eq!(session.timing(), &Timing::Ptp);
        assert!(wait_for(|| session.counts().packets > 300));
        assert!(bounded(played(&session)));

        // The device restarts on its own media clock, far from PTP, and says
        // so in its description.
        *answer.lock().unwrap() = sender_clocked_sdp(&first);
        sender.restart(FAR);
        let (mut cursor, mut seen) = (0, Vec::new());
        assert!(
            wait_for(|| {
                events(&session, &mut cursor, &mut seen);
                seen.contains(&ReceiveEvent::RetimedFromPackets {
                    kind: MediaClockKind::Sender,
                })
            }),
            "{seen:?}"
        );
        let why = Why::SenderMediaClock;
        assert_eq!(session.timing_now(), Timing::Stream { why });
        assert_eq!(session.timing(), &Timing::Ptp, "as it started");
        assert!(seen.contains(&ReceiveEvent::MediaClockChanged {
            from: MediaClockKind::Direct { offset: 1_000 },
            to: MediaClockKind::Sender
        }));
        let anchor = session.anchor().read();
        assert!(anchor.playing);
        assert_eq!(anchor.offset, 0);
        // Played from its packets: a second of them, then exact and prompt.
        let packets = session.counts().packets;
        assert!(wait_for(|| session.counts().packets > packets + 1_000));
        let ahead = played(&session);
        assert!(bounded(ahead), "newest {ahead} frames ahead");
    });
}

#[test]
fn a_sender_clocked_stream_announced_direct_after_a_restart_is_played_by_ptp() {
    judged::judged(|| {
        if !loopback_multicast() {
            return;
        }
        let group = Ipv4Addr::new(239, 69, 246, 31);
        let port = 5140;
        let first = stream("retimed back", group, port, None);
        let answer = Arc::new(Mutex::new(sender_clocked_sdp(&first)));
        let url = rtsp_server(answer.clone());
        let sender = multicast_sender(group, port, FAR);
        let session = ReceiveSession::start_with(
            ReceiveTarget::one(Ipv4Addr::LOCALHOST, &first),
            ReceiveClock::Host(local_clock()),
            ReceiveOptions::default(),
            StreamDescription::of(&first)
                .media_clock(MediaClockKind::Sender.clone())
                .read_again_from(DescriptionSource::Rtsp { url }),
        )
        .expect("the receiver starts");
        let why = Why::SenderMediaClock;
        assert_eq!(session.timing(), &Timing::Stream { why });
        assert!(wait_for(|| session.counts().packets > 300));
        assert!(bounded(played(&session)));

        // Locked to PTP again, the device restarts at offset 0 and says so.
        *answer.lock().unwrap() = stream("retimed back", group, port, Some(0)).to_sdp();
        sender.restart(0);
        let (mut cursor, mut seen) = (0, Vec::new());
        assert!(
            wait_for(|| {
                events(&session, &mut cursor, &mut seen);
                seen.contains(&ReceiveEvent::RetimedByPtp { offset: 0 })
            }),
            "{seen:?}"
        );
        assert_eq!(session.timing_now(), Timing::Ptp);
        let packets = session.counts().packets;
        assert!(wait_for(|| session.counts().packets > packets + 500));
        assert_eq!(session.media().offset, 0);
        let ahead = played(&session);
        assert!(bounded(ahead), "newest {ahead} frames ahead");
        assert!(session.anchor().read().playing);
    });
}

/// What `start` gives on a port the system calls free: the port is
/// released before `start` binds it, so another program may take it in
/// between; another port is then tried.
fn on_free_port<T>(mut start: impl FnMut(u16) -> io::Result<T>) -> (u16, T) {
    for _ in 0..20 {
        let port = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        match start(port) {
            Ok(started) => return (port, started),
            Err(error) if error.kind() == io::ErrorKind::AddrInUse => continue,
            Err(error) => panic!("could not start on port {port}: {error}"),
        }
    }
    panic!("no free port taken in 20 tries");
}

/// A unicast description, as a file given to `anyway receive --sdp`
/// holds it: the connection address is this host's, with no time to
/// live, and a source filter naming the sender.
fn unicast_sdp(port: u16, source: Ipv4Addr) -> String {
    format!(
        "v=0\r\no=- 9 1 IN IP4 {source}\r\ns=Unicast\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\n\
         m=audio {port} RTP/AVP 97\r\na=rtpmap:97 L24/48000/2\r\na=ptime:1\r\n\
         a=source-filter: incl IN IP4 127.0.0.1 {source}\r\n\
         a=ts-refclk:ptp=IEEE1588-2008:00-11-22-FF-FE-33-44-55:0\r\na=mediaclk:direct=0\r\n"
    )
}

/// As the command does with a description: its first stream, the sources
/// its include filter allows, and its media clock.
fn read_description(text: &str) -> (StreamInfo, Vec<Ipv4Addr>, MediaClockKind) {
    let sdp = Sdp::parse(text).expect("the description parses");
    let stream = sdp.streams().remove(0);
    let sources = sdp.include_sources(stream.destination).unwrap_or_default();
    let kind = MediaClockKind::of(&sdp, &stream);
    (stream, sources, kind)
}

#[test]
fn a_unicast_stream_from_a_description_file_is_received_exactly() {
    judged::judged(|| {
        let (port, session) = on_free_port(|port| {
            let (described, sources, kind) =
                read_description(&unicast_sdp(port, Ipv4Addr::LOCALHOST));
            assert_eq!(described.destination, Ipv4Addr::LOCALHOST);
            assert!(!described.destination.is_multicast());
            assert_eq!(sources, [Ipv4Addr::LOCALHOST]);
            // As `anyway receive --sdp` starts it, timed by "PTP".
            ReceiveSession::start_with(
                ReceiveTarget::one(Ipv4Addr::LOCALHOST, &described),
                ReceiveClock::Ptp(None),
                ReceiveOptions::default(),
                StreamDescription::of(&described)
                    .media_clock(kind)
                    .sources(sources)
                    .read_again_from(DescriptionSource::Fixed),
            )
        });
        assert_eq!(session.source_warning(), None);
        // This machine's own address: nothing said of it.
        let (mut cursor, mut seen) = (0, Vec::new());
        events(&session, &mut cursor, &mut seen);
        assert!(
            !seen
                .iter()
                .any(|e| matches!(e, ReceiveEvent::NotThisMachinesAddress { .. })),
            "{seen:?}"
        );
        let _sender = Sender::start(
            UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap(),
            (Ipv4Addr::LOCALHOST, port),
            0,
        );
        assert!(wait_for(|| session.counts().packets > 500));
        // No PTP service was given, so it is timed from its packets; exact.
        assert!(session.stream_timed());
        let ahead = played(&session);
        assert!(bounded(ahead), "newest {ahead} frames ahead");
        assert_eq!(session.health(), Health::Running);
        assert_eq!(session.foreign_packets(), 0);
        assert_eq!(session.counts().rejected, 0);

        // The same timed by a "PTP" clock: exact, at offset 0.
        let (port, timed) = on_free_port(|port| {
            let (described, _, kind) = read_description(&unicast_sdp(port, Ipv4Addr::LOCALHOST));
            ReceiveSession::start_with(
                ReceiveTarget::one(Ipv4Addr::LOCALHOST, &described),
                ReceiveClock::Host(local_clock()),
                ReceiveOptions::default(),
                StreamDescription::of(&described)
                    .media_clock(kind)
                    .read_again_from(DescriptionSource::Fixed),
            )
        });
        let _sender = Sender::start(
            UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap(),
            (Ipv4Addr::LOCALHOST, port),
            0,
        );
        assert!(wait_for(|| timed.counts().packets > 500));
        assert_eq!(timed.timing(), &Timing::Ptp);
        let ahead = played(&timed);
        assert!(bounded(ahead), "newest {ahead} frames ahead");
    });
}

/// Over RTSP, and read again once the stream stops arriving from the
/// sender it names: a description whose source filter names another
/// sender makes the session take that sender's packets, with no group to
/// join or leave. (A stream is read again only when it is timed by PTP, or
/// its media clock is the sender's own, as here.)
#[test]
fn a_unicast_stream_described_over_rtsp_follows_its_source_filter() {
    judged::judged(|| {
        let first = Ipv4Addr::LOCALHOST;
        // A second loopback address to send from, where the system has one
        // (Linux gives all of 127/8 to loopback; macOS only 127.0.0.1).
        let second = Ipv4Addr::new(127, 0, 0, 2);
        let Ok(from_second) = UdpSocket::bind((second, 0)) else {
            eprintln!("skipped: no second loopback address");
            return;
        };
        let own_clock = |text: String| text.replace("a=mediaclk:direct=0", "a=mediaclk:sender");
        let answer = Arc::new(Mutex::new(String::new()));
        let url = rtsp_server(answer.clone());
        let (port, session) = on_free_port(|port| {
            *answer.lock().unwrap() = own_clock(unicast_sdp(port, first));
            let text = anyway_stream::ravenna::describe_url(&url, Duration::from_secs(3))
                .expect("described");
            let (described, sources, kind) = read_description(&text);
            assert_eq!(kind, MediaClockKind::Sender);
            ReceiveSession::start_with(
                ReceiveTarget::one(Ipv4Addr::LOCALHOST, &described),
                ReceiveClock::Ptp(None),
                ReceiveOptions::default(),
                StreamDescription::of(&described)
                    .media_clock(kind)
                    .sources(sources)
                    .read_again_from(DescriptionSource::Rtsp { url: url.clone() }),
            )
        });
        let sender = Sender::start(
            UdpSocket::bind((first, 0)).unwrap(),
            (Ipv4Addr::LOCALHOST, port),
            0,
        );
        assert!(wait_for(|| session.counts().packets > 300));
        assert!(bounded(played(&session)));
        // The device now sends from its other address, and says so.
        *answer.lock().unwrap() = own_clock(unicast_sdp(port, second));
        drop(sender);
        let _sender = Sender::start(from_second, (Ipv4Addr::LOCALHOST, port), 0);
        let (mut cursor, mut seen) = (0, Vec::new());
        assert!(
            wait_for(|| {
                events(&session, &mut cursor, &mut seen);
                seen.contains(&ReceiveEvent::SourcesFollowed {
                    sources: vec![second],
                })
            }),
            "{seen:?}"
        );
        assert_eq!(session.source_warning(), None);
        assert_eq!(session.health(), Health::Running);
        let packets = session.counts().packets;
        assert!(wait_for(|| session.counts().packets > packets + 500));
        let ahead = played(&session);
        assert!(bounded(ahead), "newest {ahead} frames ahead");
    });
}

/// A unicast description naming an address that is not this machine's (a
/// device that writes its own address there, say): said at the start, and
/// the stream is still received on the port it gives.
#[test]
fn a_unicast_destination_not_of_this_machine_is_said() {
    judged::judged(|| {
        let elsewhere = Ipv4Addr::new(192, 0, 2, 1);
        let (port, session) = on_free_port(|port| {
            let text = unicast_sdp(port, Ipv4Addr::LOCALHOST)
                .replace("c=IN IP4 127.0.0.1", &format!("c=IN IP4 {elsewhere}"));
            let (described, _, kind) = read_description(&text);
            assert_eq!(described.destination, elsewhere);
            ReceiveSession::start_with(
                ReceiveTarget::one(Ipv4Addr::LOCALHOST, &described),
                ReceiveClock::Ptp(None),
                ReceiveOptions::default(),
                StreamDescription::of(&described).media_clock(kind),
            )
        });
        let (mut cursor, mut seen) = (0, Vec::new());
        events(&session, &mut cursor, &mut seen);
        assert!(
            seen.contains(&ReceiveEvent::NotThisMachinesAddress { address: elsewhere }),
            "{seen:?}"
        );
        let _sender = Sender::start(
            UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap(),
            (Ipv4Addr::LOCALHOST, port),
            0,
        );
        assert!(wait_for(|| session.counts().packets > 300));
        assert!(bounded(played(&session)));
    });
}
