// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The sessions that receive and send a stream, through real sockets: on
//! the loopback interface, or on the one `ANYWAY_STREAM_TEST_INTERFACE` names.

#[path = "../src/env_alias.rs"]
mod env_alias;

use std::net::Ipv4Addr;
use std::time::{Duration, Instant};

use anyway_stream::browse::{Browser, Lookup, StreamEvent, Via};
use anyway_stream::clock::ClockModel;
use anyway_stream::net;
use anyway_stream::proto::pcm::Encoding;
use anyway_stream::proto::sap::{self, SapPacket};
use anyway_stream::proto::sdp::{RefClock, StreamInfo};
use anyway_stream::receive_session::{Health, ReceiveOptions, ReceiveSession, Timing, Why};
use anyway_stream::send_session::{PacketSource, SendConfig, SendError, SendSession, Tone};

/// The interface the tests that send and receive real multicast use: the
/// one whose address is in `ANYWAY_STREAM_TEST_INTERFACE`, or else the loopback
/// interface if multicast works on it here (proved by sending a packet to
/// a group and hearing it, once), and else none: the test says
/// "skipped: set ANYWAY_STREAM_TEST_INTERFACE" and returns. Never another
/// interface, since these tests send announcements and audio to groups
/// that devices on a real audio network may be listening to.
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

/// Whether a packet sent to a multicast group out of `interface` is heard
/// by a socket that joined the group on it. On a private group and port,
/// with nothing else listening.
fn multicast_works_on(interface: Ipv4Addr) -> bool {
    let group = Ipv4Addr::new(239, 69, 250, 250);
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

/// With no interface named, the tests that send multicast stay on the
/// loopback interface, where no device on a real network hears them.
#[test]
fn the_tests_stay_off_real_interfaces_unless_one_is_named() {
    if let Ok(named) = env_alias::var("ANYWAY_STREAM_TEST_INTERFACE") {
        assert_eq!(interface(), Some(named.parse().unwrap()));
    } else if let Some(chosen) = interface() {
        assert!(chosen.is_loopback(), "{chosen}");
    }
}

fn stream(origin: Ipv4Addr, destination: Ipv4Addr) -> StreamInfo {
    StreamInfo {
        name: "session test".to_string(),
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

#[test]
fn a_session_stops_when_dropped() {
    let Some(interface) = interface() else { return };
    let stream = stream(interface, Ipv4Addr::new(239, 69, 250, 1));
    let session = ReceiveSession::start(interface, &stream, None, ReceiveOptions::default())
        .expect("the session starts");
    assert!(matches!(
        session.timing(),
        Timing::Stream {
            why: Why::NoPtpNamed
        }
    ));
    assert!(session.stream_timed());
    assert!(!session.settled());
    assert_eq!(session.stats().packets, 0);
    // A recording reads a stream timed from its packets 250 ms behind.
    assert_eq!(session.read_behind_frames(), 12_000);

    // A sound card's callback may outlive the session it reads from.
    let mut reader = session.reader();
    let dropping = Instant::now();
    drop(session);
    assert!(dropping.elapsed().as_secs_f64() < 1.0);
    let mut audio = [1.0f32; 96];
    reader.read(0, &mut audio);
    assert!(audio.iter().all(|sample| *sample == 0.0));
}

#[test]
fn a_session_reports_its_health() {
    let Some(interface) = interface() else { return };
    let stream = stream(interface, Ipv4Addr::new(239, 69, 250, 8));
    let mut session = ReceiveSession::start(interface, &stream, None, ReceiveOptions::default())
        .expect("the session starts");
    assert_eq!(session.health(), Health::Running);
    assert_eq!(session.last_packet_ns(), None);
    session.stop();
    assert_eq!(session.health(), Health::Stopped);
}

#[test]
fn a_session_of_256_channels_starts() {
    // As wide as the Mac sound card receives.
    let Some(interface) = interface() else { return };
    let mut stream = stream(interface, Ipv4Addr::new(239, 69, 250, 9));
    stream.channels = 256;
    let mut session = ReceiveSession::start(interface, &stream, None, ReceiveOptions::default())
        .expect("a 256-channel session starts");
    assert_eq!(session.health(), Health::Running);
    session.stop();
}

fn config(destination: Option<Ipv4Addr>, channels: u16) -> SendConfig {
    let mut config = SendConfig::new("session test", channels);
    config.destination = destination;
    config
}

/// `config` with the changes made by `change`: the way a caller outside
/// the crate sets the fields it wants, as `SendConfig` is non-exhaustive.
fn with(mut config: SendConfig, change: impl FnOnce(&mut SendConfig)) -> SendConfig {
    change(&mut config);
    config
}

fn free_running() -> ClockModel {
    ClockModel::fixed(net::local_now_ns(), net::system_tai_ns())
}

#[test]
fn a_tone_sent_is_received() {
    let Some(interface) = interface() else { return };
    let group = Ipv4Addr::new(239, 69, 250, 2);
    let mut sender = SendSession::open(interface, config(Some(group), 2), None, free_running())
        .expect("the sender opens");
    let receiver = ReceiveSession::start(interface, sender.stream(), None, {
        let mut options = ReceiveOptions::default();
        options.stream_clock = true;
        options
    })
    .expect("the receiver starts");

    let mut tone = Tone::new(1000.0, -20.0, 48_000, 2);
    let began = Instant::now();
    while began.elapsed().as_secs_f64() < 3.0 {
        sender.send_next(&mut tone);
    }
    assert!(sender.sent() > 2900, "sent {}", sender.sent());

    let stats = receiver.stats();
    assert!(stats.packets > 2500, "received {}", stats.packets);
    let newest = receiver.last_packet_ns().expect("a packet arrived");
    assert!(newest <= net::local_now_ns() && net::local_now_ns() - newest < 1_000_000_000);
    assert_eq!(stats.lost, 0);
    let mut reader = receiver.reader();
    let head = reader.head().expect("audio arrived");
    let mut audio = [0f32; 960];
    reader.read(head.wrapping_sub(4800), &mut audio);
    let peak = audio
        .iter()
        .fold(0f32, |peak, sample| peak.max(sample.abs()));
    let level = 20.0 * peak.log10();
    assert!((level + 20.0).abs() < 0.5, "peak {level:.2} dBFS");
}

/// Through real sockets: the counts are read without the receiver's lock,
/// a sender that stalls and rejoins the present skips its sequence numbers
/// as far as its timestamps (ST 2110-10 clause 7.7.1: regular steps), so
/// the packets not sent are counted lost, not a restart, and a playout
/// reading the ring says the silence was missing audio.
#[test]
fn a_senders_rejoin_after_a_stall_is_counted_as_loss_and_its_silence_said() {
    use anyway_stream::delivery::SilenceCause;
    use anyway_stream::playout::Playout;

    let Some(interface) = interface() else { return };
    let group = Ipv4Addr::new(239, 69, 250, 12);
    let mut sender = SendSession::open(interface, config(Some(group), 2), None, free_running())
        .expect("the sender opens");
    let receiver = ReceiveSession::start(interface, sender.stream(), None, {
        let mut options = ReceiveOptions::default();
        options.stream_clock = true;
        options
    })
    .expect("the receiver starts");
    let counts = receiver.counts_reader();

    let mut tone = Tone::new(1000.0, -20.0, 48_000, 2);
    let send_for = |sender: &mut SendSession, tone: &mut Tone, seconds: f64| {
        let began = Instant::now();
        while began.elapsed().as_secs_f64() < seconds {
            sender.send_next(tone);
        }
    };
    send_for(&mut sender, &mut tone, 0.6);
    std::thread::sleep(Duration::from_millis(250));
    send_for(&mut sender, &mut tone, 0.6);
    std::thread::sleep(Duration::from_millis(50));

    let got = counts.read();
    assert!(got.packets > 1000, "received {}", got.packets);
    // 250 ms stalled: about 250 packets skipped, one packet time each. A
    // loaded machine stalls the sending loop by itself as well, and each
    // such stall is skipped and counted the same way, so the upper bound
    // is wide; what must hold is that heard and skipped packets together
    // cover the time sent.
    assert!((200..900).contains(&got.lost), "{got:?}");
    assert!((1300..2200).contains(&(got.packets + got.lost)), "{got:?}");
    assert_eq!((got.duplicates, got.late), (0, 0), "{got:?}");
    assert_eq!(
        (got.timestamp_jumps, got.sequence_restarts, got.ssrc_changes),
        (0, 0, 0),
        "{got:?}"
    );
    assert_eq!(receiver.counts(), got);
    assert_eq!(receiver.stats().lost, got.lost);

    // Play the last second of the ring, after the fact.
    let mut reader = receiver.reader();
    let head = reader.head().expect("audio arrived");
    let mut playout = Playout::new(2, 48_000, 48_000);
    let log = playout.delivery();
    let mut block = [0f32; 2 * 480];
    let mut at = head.wrapping_sub(57_600);
    while head.wrapping_sub(at) as i32 > 960 {
        playout.render(&mut reader, (at, 0.0), &mut block);
        at = at.wrapping_add(480);
    }
    let mut runs = log.cursor();
    let run = runs.next_run().expect("the rejoin played as silence");
    assert_eq!(runs.next_run(), None);
    assert_eq!(run.cause, SilenceCause::Missing, "{run:?}");
    assert_eq!(run.frames, run.media_frames as u64);
    let ms = run.frames as f64 / 48.0;
    // The run is the packets not sent, one packet time each: no more than
    // the lost count says (the stall itself is about 250 ms, and a loaded
    // machine adds to both alike).
    assert!(
        ms >= 200.0 && ms <= got.lost as f64 + 20.0,
        "{ms} ms of silence, {} packets lost",
        got.lost
    );
}

#[test]
fn bad_send_requests_are_refused() {
    let Some(interface) = interface() else { return };
    let text = |result: Result<SendSession, SendError>| match result {
        Ok(_) => panic!("accepted"),
        Err(error) => error.to_string(),
    };
    for channels in [0, 9] {
        assert_eq!(
            text(SendSession::open(
                interface,
                config(None, channels),
                None,
                free_running()
            )),
            "channels must be 1 to 8 (the most a 1 ms L24 packet interoperates with)"
        );
    }
    assert_eq!(
        text(SendSession::open(
            interface,
            config(Some(Ipv4Addr::UNSPECIFIED), 2),
            None,
            free_running()
        )),
        "0.0.0.0 is neither a multicast group nor a unicast address a stream can be sent to"
    );
    // A unicast address is taken (ST 2110-10 clause 6.5): see
    // `a_stream_sent_to_a_unicast_address_arrives_bit_for_bit`.
}

#[test]
fn a_session_id_of_zero_or_past_32_bits_is_refused() {
    let Some(interface) = interface() else { return };
    for id in [0, u32::MAX as u64 + 1, u64::MAX] {
        let refused = SendSession::open(
            interface,
            with(config(Some(Ipv4Addr::new(239, 69, 250, 10)), 2), |c| {
                c.session_id = Some(id)
            }),
            None,
            free_running(),
        );
        match refused {
            Err(error @ SendError::SessionId(asked)) => {
                assert_eq!(asked, id);
                assert_eq!(
                    error.to_string(),
                    format!("session id {id} is out of range: it must be 1 to 4294967295")
                );
            }
            Err(error) => panic!("refused for another reason: {error}"),
            Ok(_) => panic!("session id {id} accepted"),
        }
    }
    // The ends of the range are taken.
    for id in [1, u32::MAX as u64] {
        let session = SendSession::open(
            interface,
            with(config(Some(Ipv4Addr::new(239, 69, 250, 10)), 2), |c| {
                c.session_id = Some(id)
            }),
            None,
            free_running(),
        )
        .expect("the sender opens");
        assert_eq!(session.stream().session_id, id);
    }
}

#[test]
fn a_given_session_id_is_announced() {
    let Some(interface) = interface() else { return };
    let listener = net::open_receiver(sap::MULTICAST, sap::PORT, interface, true)
        .expect("the announcements can be heard");
    let id = 0x5eed_0001;
    let mut sender = SendSession::open(
        interface,
        with(config(Some(Ipv4Addr::new(239, 69, 250, 11)), 2), |c| {
            c.name = "session given id".to_string();
            c.session_id = Some(id);
        }),
        None,
        free_running(),
    )
    .expect("the sender opens");
    assert_eq!(sender.stream().session_id, id);
    // Not the one derived from the address and the name.
    assert_ne!(
        anyway_stream::send_session::session_id(interface, "session given id"),
        id
    );

    let mut tone = Tone::new(1000.0, -20.0, 48_000, 2);
    sender.send_next(&mut tone);
    let until = Instant::now() + Duration::from_secs(1);
    let mut buf = [0u8; 2048];
    let mut heard = None;
    while heard.is_none() && Instant::now() < until {
        let Ok(length) = listener.recv(&mut buf) else {
            continue;
        };
        let Ok(packet) = SapPacket::parse(&buf[..length]) else {
            continue;
        };
        if !packet.deletion && packet.payload.contains("session given id") {
            heard = Some(packet.payload.to_string());
        }
    }
    let sdp = heard.expect("the stream was announced");
    let origin = sdp
        .lines()
        .find(|line| line.starts_with("o="))
        .expect("an origin line");
    assert_eq!(origin.split(' ').nth(1), Some(id.to_string().as_str()));
    // The announcement carries the source filter (ST 2110-10 clause 8.4).
    assert!(
        sdp.contains(&format!(
            "a=source-filter: incl IN IP4 239.69.250.11 {interface}"
        )),
        "{sdp}"
    );
    sender.withdraw();
}

#[test]
fn a_restart_with_the_same_id_announces_a_higher_version() {
    let Some(interface) = interface() else { return };
    let id = 0x5eed_0002;
    let open = || {
        SendSession::open(
            interface,
            with(config(Some(Ipv4Addr::new(239, 69, 250, 13)), 2), |c| {
                c.name = "session restarted".to_string();
                c.session_id = Some(id);
            }),
            None,
            free_running(),
        )
        .expect("the sender opens")
    };
    let first = open();
    let (origin, version) = (first.stream().origin, first.stream().session_version);
    drop(first);
    // At once, in the same second: still a higher version.
    let second = open();
    let stream = second.stream();
    assert_eq!((stream.session_id, stream.origin), (id, origin));
    assert!(stream.session_version > version);
    let sdp = stream.to_sdp();
    assert!(
        sdp.contains(&format!("o=- {id} {} IN IP4 ", stream.session_version)),
        "{sdp}"
    );
}

#[test]
fn a_stall_is_rejoined_without_a_burst() {
    let Some(interface) = interface() else { return };
    let group = Ipv4Addr::new(239, 69, 250, 3);
    // Somewhere for the packets to go: on Windows a send on loopback to a
    // group no socket of the machine has joined fails (WSAENETUNREACH;
    // see send_session's a_session_sends_on_loopback_to_a_heard_and_an_unheard_group),
    // and would not be counted as sent.
    let _member = net::open_receiver(group, 5004, interface, true).expect("a member");
    let mut sender = SendSession::open(interface, config(Some(group), 2), None, free_running())
        .expect("the sender opens");
    let mut tone = Tone::new(1000.0, -20.0, 48_000, 2);
    for _ in 0..20 {
        assert!(!sender.send_next(&mut tone).resynced);
    }
    std::thread::sleep(Duration::from_millis(250));
    // The 250 packets missed are not sent late: the stream rejoins now.
    assert!(sender.send_next(&mut tone).resynced);
    assert_eq!(sender.sent(), 20);
    let next = sender.send_next(&mut tone);
    assert!(!next.resynced && next.late_ns < 50_000_000);
    assert_eq!(sender.sent(), 21);
}

/// How many withdrawals of the stream named arrive: it waits (up to two
/// seconds) for `expected`, then another 150 ms for more than that. A
/// withdrawal is sent before `drop` or `withdraw` returns, so the ones due
/// are waiting in the socket already.
fn withdrawals(listener: &std::net::UdpSocket, name: &str, expected: usize) -> usize {
    let began = Instant::now();
    let mut settled = None;
    let mut buf = [0u8; 2048];
    let mut count = 0;
    loop {
        let now = Instant::now();
        if count >= expected {
            let until = *settled.get_or_insert(now + Duration::from_millis(150));
            if now >= until {
                return count;
            }
        } else if now - began > Duration::from_secs(2) {
            return count;
        }
        let Ok(length) = listener.recv(&mut buf) else {
            continue;
        };
        if let Ok(packet) = SapPacket::parse(&buf[..length]) {
            count += (packet.deletion && packet.payload.contains(name)) as usize;
        }
    }
}

/// Sends until the stream has been announced: a call that finds this
/// thread was held up for over 100 ms rejoins the present instead
/// (`resynced`), sending and announcing nothing, and a stream that was
/// never announced is not withdrawn.
fn announce(sender: &mut SendSession, tone: &mut Tone) {
    for _ in 0..2_000 {
        if sender.announced() > 0 {
            return;
        }
        sender.send_next(tone);
    }
    panic!("the stream was not announced in 2,000 calls");
}

#[test]
fn a_stream_is_withdrawn_once_however_it_ends() {
    let Some(interface) = interface() else { return };
    let listener = net::open_receiver(sap::MULTICAST, sap::PORT, interface, true)
        .expect("the announcements can be heard");
    let open = |name: &str, last: u8| {
        SendSession::open(
            interface,
            with(config(Some(Ipv4Addr::new(239, 69, 250, last)), 2), |c| {
                c.name = name.to_string()
            }),
            None,
            free_running(),
        )
        .expect("the sender opens")
    };
    let mut tone = Tone::new(1000.0, -20.0, 48_000, 2);
    // Never announced, so there is nothing to withdraw: a sender that
    // fails to start says nothing on the network.
    drop(open("session unsent", 6));
    assert_eq!(withdrawals(&listener, "session unsent", 0), 0);
    // Announced, then dropped without a word.
    let mut sender = open("session dropped", 4);
    announce(&mut sender, &mut tone);
    drop(sender);
    assert_eq!(withdrawals(&listener, "session dropped", 3), 3);
    // Withdrawn, then dropped.
    let mut sender = open("session withdrawn", 5);
    announce(&mut sender, &mut tone);
    sender.withdraw();
    drop(sender);
    assert_eq!(withdrawals(&listener, "session withdrawn", 3), 3);
    // Replaced by a newer session: let go without a withdrawal.
    let mut sender = open("session replaced", 8);
    announce(&mut sender, &mut tone);
    sender.leave_announced();
    drop(sender);
    assert_eq!(withdrawals(&listener, "session replaced", 0), 0);
    // Several together: each three times, in the time one takes.
    let mut senders: Vec<_> = (20..36)
        .map(|n| open(&format!("session together {n}"), n))
        .collect();
    senders
        .iter_mut()
        .for_each(|sender| announce(sender, &mut tone));
    senders.push(open("session together unsent", 36));
    let began = Instant::now();
    SendSession::withdraw_all(&mut senders);
    drop(senders);
    // One by one they can't take less than 640 ms, on any machine.
    let took = began.elapsed();
    assert!(took < Duration::from_millis(620), "{took:?}");
    assert_eq!(withdrawals(&listener, "session together", 48), 48);
}

#[test]
fn a_sent_stream_is_found_and_lost() {
    let Some(interface) = interface() else { return };
    let mut sender = SendSession::open(
        interface,
        with(config(Some(Ipv4Addr::new(239, 69, 250, 7)), 2), |c| {
            c.name = "browse test".to_string()
        }),
        None,
        free_running(),
    )
    .expect("the sender opens");
    let mut browser = Browser::start(interface, &Lookup::Multicast).expect("the browser starts");
    let mut tone = Tone::new(1000.0, -20.0, 48_000, 2);
    let mut events = Vec::new();

    // The first packet announces the stream.
    let began = Instant::now();
    let mut found = false;
    while !found && began.elapsed().as_secs_f64() < 3.0 {
        sender.send_next(&mut tone);
        browser.poll(&mut events).expect("the poll works");
        found = events.iter().any(|event| {
            matches!(event, StreamEvent::Found { stream, via: Via::Sap, .. }
                if stream.name == "browse test")
        });
    }
    assert!(found, "never found: {events:?}");
    assert!(browser.find("browse").is_some());
    assert!(browser.heard().contains(&"browse test".to_string()));

    sender.withdraw();
    events.clear();
    let began = Instant::now();
    let mut lost = false;
    while !lost && began.elapsed().as_secs_f64() < 1.0 {
        browser.poll(&mut events).expect("the poll works");
        lost = events.iter().any(|event| {
            matches!(event, StreamEvent::Lost { name, via: Via::Sap, .. } if name == "browse test")
        });
    }
    assert!(lost, "never lost: {events:?}");
}

// ST 2110-30 Level A evidence: 48 kHz, 1 ms packets, 1 to 8 channels.
// Each stream carries a pattern that tells every frame of every channel
// from all others, so a lost, repeated, or swapped-channel frame fails.

/// The L24 pattern: the sample of channel `c` at frame `n`, as an integer.
fn l24_pattern(n: u32, c: usize) -> i32 {
    ((n as u64 + c as u64 * 1_000_003) % 8_000_000) as i32 - 4_000_000
}

/// The L16 pattern, likewise.
fn l16_pattern(n: u32, c: usize) -> i16 {
    (((n as u64 + c as u64 * 1_009) % 60_000) as i32 - 30_000) as i16
}

/// Fills each packet with `l24_pattern` of its frame counter.
struct Pattern {
    channels: usize,
    next: u32,
}

impl PacketSource for Pattern {
    fn fill(
        &mut self,
        frame: i64,
        _: &ClockModel,
        _: &anyway_stream::clock::MediaClock,
        samples: &mut [f32],
    ) -> i64 {
        for frame_samples in samples.chunks_exact_mut(self.channels) {
            for (c, sample) in frame_samples.iter_mut().enumerate() {
                *sample = l24_pattern(self.next, c) as f32 / 8_388_608.0;
            }
            self.next += 1;
        }
        frame
    }
}

/// Reads the last `window` frames the receiver holds and checks each
/// sample against `expect(frame number, channel)`, the frame number being
/// read from channel 0 of the first frame (`first`) and counting up.
fn check_pattern(
    receiver: &ReceiveSession,
    channels: usize,
    window: usize,
    first: impl Fn(f32) -> u32,
    expect: impl Fn(u32, usize) -> f32,
) {
    let mut reader = receiver.reader();
    let head = reader.head().expect("audio arrived");
    let mut audio = vec![0f32; window * channels];
    reader.read(head.wrapping_sub(window as u32), &mut audio);
    let n0 = first(audio[0]);
    for (i, frame) in audio.chunks_exact(channels).enumerate() {
        for (c, sample) in frame.iter().enumerate() {
            let want = expect(n0 + i as u32, c);
            assert_eq!(
                *sample,
                want,
                "frame {i} (pattern {}) channel {c}",
                n0 + i as u32
            );
        }
    }
}

#[test]
fn level_a_l24_streams_of_1_to_8_channels_are_received_exact() {
    let Some(interface) = interface() else { return };
    for channels in 1..=8u16 {
        // A descheduled sender (a loaded CI runner) resynchronises and
        // skips packets, which a receiver rightly counts lost: that run
        // says nothing about the receiver, so it is run again, up to
        // five times. A run with no stall must be exact.
        let mut attempt = 0;
        loop {
            attempt += 1;
            let group = Ipv4Addr::new(239, 69, 251, channels as u8);
            let mut sender = SendSession::open(
                interface,
                config(Some(group), channels),
                None,
                free_running(),
            )
            .expect("the sender opens");
            let receiver = ReceiveSession::start(interface, sender.stream(), None, {
                let mut options = ReceiveOptions::default();
                options.stream_clock = true;
                options
            })
            .expect("the receiver starts");
            let mut source = Pattern {
                channels: channels as usize,
                next: 0,
            };
            // 800 packets (0.8 s of audio), however long the sending takes.
            let deadline = Instant::now() + Duration::from_secs(60);
            let mut resynced = false;
            while sender.sent() < 800 {
                assert!(
                    Instant::now() < deadline,
                    "{channels} channels: sent {} in 60 s",
                    sender.sent()
                );
                let step = sender.send_next(&mut source);
                assert!(!step.failed, "{channels} channels: a send failed");
                resynced |= step.resynced;
            }
            let sent = sender.sent();
            if resynced && attempt < 5 {
                eprintln!("{channels} channels: sender stalled, run {attempt} again");
                continue;
            }
            assert!(!resynced, "{channels} channels: the sender stalled 5 times");
            // The last packets are on their way: wait until all have
            // arrived (or, if one never does, for the deadline).
            let deadline = Instant::now() + Duration::from_secs(10);
            while receiver.stats().packets < sent && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            let stats = receiver.stats();
            assert_eq!(stats.lost, 0, "{channels} channels");
            assert!(
                stats.packets + 5 >= sent,
                "{channels} channels: received {} of {sent}",
                stats.packets
            );
            check_pattern(
                &receiver,
                channels as usize,
                19_200,
                |x| ((x * 8_388_608.0).round() as i64 + 4_000_000) as u32,
                |n, c| l24_pattern(n, c) as f32 / 8_388_608.0,
            );
            break;
        }
    }
}

#[test]
fn level_a_l16_streams_are_received_exact() {
    let Some(interface) = interface() else { return };
    for (index, channels) in [1usize, 2, 8].into_iter().enumerate() {
        let group = Ipv4Addr::new(239, 69, 251, 20 + index as u8);
        let mut info = stream(interface, group);
        info.encoding = Encoding::L16;
        info.channels = channels as u16;
        let receiver = ReceiveSession::start(interface, &info, None, {
            let mut options = ReceiveOptions::default();
            options.stream_clock = true;
            options
        })
        .expect("the receiver starts");
        // The same stream as an SDP, as a sender announces it.
        let described = anyway_stream::proto::sdp::Sdp::parse(&info.to_sdp())
            .expect("the SDP parses")
            .streams();
        assert_eq!(described.len(), 1);
        assert_eq!(described[0].encoding, Encoding::L16);
        assert_eq!(described[0].channels, channels as u16);
        let info = described.into_iter().next().unwrap();
        let socket = net::open_sender(interface, 1, 0).expect("a sender socket");
        let mut packet = vec![0u8; 12 + 48 * channels * 2];
        let began = Instant::now();
        let packets = 800u32;
        for p in 0..packets {
            let header = anyway_stream::proto::rtp::RtpHeader {
                marker: false,
                payload_type: info.payload_type,
                sequence: p as u16,
                timestamp: p * 48,
                ssrc: 0x1234_5678,
            };
            header.write(&mut packet);
            for f in 0..48u32 {
                for c in 0..channels {
                    let at = 12 + (f as usize * channels + c) * 2;
                    packet[at..at + 2].copy_from_slice(&l16_pattern(p * 48 + f, c).to_be_bytes());
                }
            }
            while began.elapsed() < Duration::from_millis(p as u64) {
                std::thread::sleep(Duration::from_micros(100));
            }
            socket.send_to(&packet, (group, info.port)).expect("sent");
        }
        std::thread::sleep(Duration::from_millis(100));
        let stats = receiver.stats();
        assert_eq!(stats.lost, 0, "{channels} channels");
        assert!(
            stats.packets + 5 >= packets as u64,
            "{channels} channels: received {}",
            stats.packets
        );
        check_pattern(
            &receiver,
            channels,
            19_200,
            |x| ((x * 32_768.0).round() as i64 + 30_000) as u32,
            |n, c| l16_pattern(n, c) as f32 / 32_768.0,
        );
    }
}

/// ST 2110-10 clause 6.5: 224.0.0.0/24 and 224.0.1.0/24 are the multicast
/// control blocks, which a media sender must not send to.
#[test]
fn a_destination_in_a_multicast_control_block_is_refused() {
    let Some(interface) = interface() else { return };
    for group in [
        Ipv4Addr::new(224, 0, 0, 1),
        Ipv4Addr::new(224, 0, 0, 251),
        Ipv4Addr::new(224, 0, 0, 255),
        Ipv4Addr::new(224, 0, 1, 129),
    ] {
        let Err(error) = SendSession::open(interface, config(Some(group), 2), None, free_running())
        else {
            panic!("{group} accepted");
        };
        let text = error.to_string();
        assert!(
            text.contains(&group.to_string()) && text.contains("control"),
            "{text}"
        );
    }
    // The blocks' neighbours are not control blocks.
    for group in [Ipv4Addr::new(224, 0, 2, 1), Ipv4Addr::new(239, 69, 252, 1)] {
        SendSession::open(interface, config(Some(group), 2), None, free_running())
            .unwrap_or_else(|e| panic!("{group}: {e}"));
    }
}

/// The group chosen when none is given is never in a control block.
#[test]
fn the_default_group_is_never_in_a_control_block() {
    let interface = Ipv4Addr::new(192, 0, 2, 1);
    for n in 0..20_000 {
        let group = anyway_stream::send_session::default_group(interface, &format!("stream {n}"));
        assert_eq!(group.octets()[..2], [239, 69], "{group}");
    }
}

/// ST 2110-10 clause 8.4: the SDP carries a source filter naming the
/// group and the sender (RFC 4570), at media level; the receiver's parser
/// reads it back, and a stream with it is received.
#[test]
fn a_sent_stream_carries_a_source_filter() {
    let Some(interface) = interface() else { return };
    let group = Ipv4Addr::new(239, 69, 252, 7);
    let sender = SendSession::open(interface, config(Some(group), 2), None, free_running())
        .expect("the sender opens");
    assert_eq!(sender.stream().source, Some(interface));
    let sdp = sender.stream().to_sdp();
    let line = format!("a=source-filter: incl IN IP4 {group} {interface}");
    let media = sdp.split("m=audio").nth(1).expect("a media section");
    assert!(media.contains(&line), "{sdp}");
    assert!(!sdp
        .split("m=audio")
        .next()
        .unwrap()
        .contains("source-filter"));
    let parsed = anyway_stream::proto::sdp::Sdp::parse(&sdp)
        .expect("parses")
        .streams();
    assert_eq!(parsed[0].source, Some(interface));
}

/// A value for each sample of each frame, unlike its neighbours.
fn sample_at(frame: i64, channel: usize) -> f32 {
    let mixed = (frame as u32)
        .wrapping_mul(2_654_435_761)
        .wrapping_add(channel as u32 * 40_503);
    ((mixed >> 16) as f32 / 32_768.0 - 1.0) * 0.5
}

/// Samples settled by their frame alone, so a packet's audio is known
/// from its timestamp.
struct Known(usize);

impl PacketSource for Known {
    fn fill(
        &mut self,
        frame: i64,
        _: &ClockModel,
        _: &anyway_stream::clock::MediaClock,
        samples: &mut [f32],
    ) -> i64 {
        for (n, frame_samples) in samples.chunks_exact_mut(self.0).enumerate() {
            for (channel, sample) in frame_samples.iter_mut().enumerate() {
                *sample = sample_at(frame + n as i64, channel);
            }
        }
        frame
    }
}

/// ST 2110-10 clause 6.5: a stream may be sent to an IPv4 unicast
/// address. Sent to a socket on 127.0.0.1, every packet arrives bit for
/// bit; its description's `c=` line names the address with no time to
/// live (that is for multicast); and it is not announced over SAP.
#[test]
fn a_stream_sent_to_a_unicast_address_arrives_bit_for_bit() {
    let listener = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    listener
        .set_read_timeout(Some(Duration::from_millis(500)))
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut sender = SendSession::open(
        Ipv4Addr::LOCALHOST,
        with(config(Some(Ipv4Addr::LOCALHOST), 2), |c| {
            c.name = "unicast test".to_string();
            c.port = port;
        }),
        None,
        free_running(),
    )
    .expect("a stream to a unicast address opens");
    let description = sender.description().to_string();
    // Both `c=` lines, session and media level, lose the time to live.
    assert_eq!(
        description.matches("\r\nc=IN IP4 127.0.0.1\r\n").count(),
        2,
        "{description}"
    );
    let parsed = anyway_stream::proto::sdp::Sdp::parse(&description).unwrap();
    let mut read_back = parsed.streams().remove(0);
    read_back.ttl = sender.stream().ttl;
    assert_eq!(&read_back, sender.stream());

    let mut source = Known(2);
    for _ in 0..50 {
        assert!(!sender.send_next(&mut source).failed);
    }
    assert_eq!(sender.announced(), 0, "not announced over SAP");
    let mut buf = [0u8; 2048];
    let mut heard = 0;
    while heard < 50 {
        let length = listener.recv(&mut buf).expect("a packet arrives");
        let packet = anyway_stream::proto::rtp::RtpPacket::parse(&buf[..length]).unwrap();
        let first = packet.header.timestamp as i64;
        let samples: Vec<f32> = (0..48)
            .flat_map(|n| (0..2).map(move |channel| sample_at(first + n, channel)))
            .collect();
        let mut expected = vec![0u8; 48 * 2 * 3];
        anyway_stream::proto::pcm::encode_f32(Encoding::L24, &samples, &mut expected);
        assert_eq!(packet.payload, &expected[..], "packet {heard}");
        heard += 1;
    }
    // Withdrawing a stream never announced sends nothing, and is fine.
    sender.withdraw();
}

/// The description a session gives (`SendSession::description`) is the
/// one it announces, and for a multicast stream sent once it is what
/// `StreamInfo::to_sdp` writes, byte for byte, as before.
#[test]
fn the_description_given_is_the_one_announced() {
    let Some(interface) = interface() else { return };
    let listener = net::open_receiver(sap::MULTICAST, sap::PORT, interface, true)
        .expect("the announcements can be heard");
    let mut sender = SendSession::open(
        interface,
        with(config(Some(Ipv4Addr::new(239, 69, 253, 50)), 2), |c| {
            c.name = "description given".to_string();
        }),
        None,
        free_running(),
    )
    .expect("the sender opens");
    assert_eq!(sender.description(), sender.stream().to_sdp());
    let mut tone = Tone::new(1000.0, -20.0, 48_000, 2);
    sender.send_next(&mut tone);
    let until = Instant::now() + Duration::from_secs(1);
    let mut buf = [0u8; 2048];
    let mut heard = None;
    while heard.is_none() && Instant::now() < until {
        let Ok(length) = listener.recv(&mut buf) else {
            continue;
        };
        if let Ok(packet) = SapPacket::parse(&buf[..length]) {
            if !packet.deletion && packet.payload.contains("s=description given\r\n") {
                heard = Some(packet.payload.to_string());
            }
        }
    }
    assert_eq!(heard.as_deref(), Some(sender.description()));
    sender.withdraw();
}
