// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! A sender that restarts on a new media clock offset, as a device does
//! when its port is reset, received and played on the loopback interface
//! only: the stream, its SAP announcements and the receiving session all
//! stay on this machine. The sound card is a mixer driven in real time by
//! the test, so nothing is heard and no device is needed.

use std::net::{IpAddr, Ipv4Addr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::sync_channel;
use std::sync::{Arc, Mutex, RwLock};
use std::thread::JoinHandle;
use std::time::Duration;

use anyway_stream::anchor::{ReceiveEvent, SourceKind};
use anyway_stream::clock::{ClockModel, MediaClock};
use anyway_stream::delivery::SilenceCause;
use anyway_stream::net::{self, local_now_ns};
use anyway_stream::playout::LinkOffset;
use anyway_stream::proto::pcm::{self, Encoding};
use anyway_stream::proto::rtp::RtpHeader;
use anyway_stream::proto::sap;
use anyway_stream::proto::sdp::{RefClock, StreamInfo};
use anyway_stream::receive_session::{ReceiveOptions, ReceiveSession};
use anyway_stream::redescribe::DescriptionSource;
use anyway_stream::stream_clock::SharedStreamClock;
use anyway_stream_audio::{feed_state, FeedConfig, FeedId, Mixer, MixerCommand, PlayerStats};

const RATE: u32 = 48_000;
const MS: i64 = 1_000_000;
/// How far a restarted sender's offset moved: half a day of frames, as
/// seen on hardware.
const SKEW: u32 = 2_000_000_000;
/// The announcing host, a documentation address: the announcements carry
/// it but go nowhere but the loopback interface.
const ORIGIN: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 5);

/// Whether multicast works on the loopback interface here (a packet sent
/// to a group out of it is heard). On Linux they fail if it does not; on
/// other systems they say "skipped" and pass (macOS CI leaves them out by
/// name). They never use another interface.
fn loopback_multicast() -> bool {
    static WORKS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let works = *WORKS.get_or_init(|| {
        let group = Ipv4Addr::new(239, 69, 251, 250);
        let Ok(listener) = net::open_receiver(group, 0, Ipv4Addr::LOCALHOST, true) else {
            return false;
        };
        let Ok(port) = listener.local_addr().map(|a| a.port()) else {
            return false;
        };
        let Ok(sender) = net::open_sender(Ipv4Addr::LOCALHOST, 1, 0) else {
            return false;
        };
        let mut buf = [0u8; 8];
        (0..20).any(|_| {
            sender.send_to(b"probe", (group, port)).is_ok()
                && listener.recv(&mut buf).is_ok_and(|n| n == 5)
        })
    });
    if !works {
        // Linux delivers multicast on loopback (CI's runner does): if it
        // does not here, that is a failure to look into, not a pass.
        if cfg!(target_os = "linux") {
            panic!("multicast does not work on the loopback interface here");
        }
        eprintln!("skipped: multicast does not work on the loopback interface here");
    }
    works
}

fn stream(group: u8, port: u16, session_id: u64, offset: u32) -> StreamInfo {
    StreamInfo {
        name: format!("Restart test {group}"),
        origin: ORIGIN,
        session_id,
        session_version: 1,
        destination: Ipv4Addr::new(239, 69, 251, group),
        port,
        ttl: 1,
        payload_type: 97,
        encoding: Encoding::L24,
        sample_rate: RATE,
        channels: 1,
        frames_per_packet: 48,
        ref_clock: RefClock::Local,
        media_clock_offset: Some(offset),
        source: None,
    }
}

/// What the simulated sender sends and announces now.
struct Sending {
    offset: u32,
    ssrc: u32,
    sequence: u16,
    /// Sends nothing before this local time: a device rebooting.
    quiet_until: i64,
    /// Before this local time its packets are made, numbered and stamped
    /// as ever, but not heard: the receiving machine asleep.
    unheard_until: i64,
    /// What it announces, if anything.
    announced: Option<StreamInfo>,
    /// The format it sends in.
    encoding: Encoding,
    payload_type: u8,
}

/// A sender of a 1 kHz tone, 1 ms packets, timed by `clock`'s model, with
/// its announcement every 100 ms, on the loopback interface.
struct Sender {
    state: Arc<Mutex<Sending>>,
    /// Packets sent; only the tests with a faked sleep read it.
    #[cfg_attr(not(feature = "test-hooks"), expect(dead_code))]
    sent: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
}

impl Sender {
    fn start(info: &StreamInfo) -> Sender {
        let state = Arc::new(Mutex::new(Sending {
            offset: info.media_clock_offset.unwrap(),
            ssrc: 0x1234_5678,
            sequence: 100,
            quiet_until: 0,
            unheard_until: 0,
            announced: Some(info.clone()),
            encoding: Encoding::L24,
            payload_type: 97,
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let sent = Arc::new(AtomicU64::new(0));
        let media = MediaClock {
            sample_rate: RATE,
            offset: 0,
        };
        let to = (info.destination, info.port);
        let audio = {
            let (state, stop, sent) = (state.clone(), stop.clone(), sent.clone());
            let socket = net::open_sender(Ipv4Addr::LOCALHOST, 1, 0).unwrap();
            std::thread::spawn(move || {
                let mut next = media.frame(local_now_ns());
                let mut packet = [0u8; 12 + 48 * 4]; // room for any encoding
                let mut samples = [0f32; 48];
                while !stop.load(Ordering::Relaxed) {
                    let now = local_now_ns();
                    let due = media.frame(now);
                    let mut sending = state.lock().unwrap();
                    if now < sending.quiet_until {
                        next = due;
                    }
                    while next + 48 <= due {
                        for (i, sample) in samples.iter_mut().enumerate() {
                            let at = (next + i as i64).rem_euclid(48) as f32 / 48.0;
                            *sample = (at * std::f32::consts::TAU).sin() * 0.5;
                        }
                        RtpHeader {
                            marker: false,
                            payload_type: sending.payload_type,
                            sequence: sending.sequence,
                            timestamp: (next as u32).wrapping_add(sending.offset),
                            ssrc: sending.ssrc,
                        }
                        .write(&mut packet);
                        let encoding = sending.encoding;
                        let length = 12 + encoding.payload_bytes(samples.len());
                        pcm::encode_f32(encoding, &samples, &mut packet[12..length]);
                        if now >= sending.unheard_until
                            && socket.send_to(&packet[..length], to).is_ok()
                        {
                            sent.fetch_add(1, Ordering::Relaxed);
                        }
                        sending.sequence = sending.sequence.wrapping_add(1);
                        next += 48;
                    }
                    drop(sending);
                    std::thread::sleep(Duration::from_micros(500));
                }
            })
        };
        let announcer = {
            let (state, stop) = (state.clone(), stop.clone());
            let socket = net::open_sender(Ipv4Addr::LOCALHOST, 1, 0).unwrap();
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    let announced = state.lock().unwrap().announced.clone();
                    if let Some(info) = announced {
                        let text = info.to_sdp();
                        let packet = sap::write(false, sap::id_hash(&text), ORIGIN, &text);
                        let _ = socket.send_to(&packet, (sap::MULTICAST, sap::PORT));
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            })
        };
        Sender {
            state,
            sent,
            stop,
            threads: vec![audio, announcer],
        }
    }

    /// Restarts: quiet for 200 ms, then a new SSRC, sequence and offset.
    fn restart(&self, offset: u32) {
        let mut sending = self.state.lock().unwrap();
        sending.offset = offset;
        sending.ssrc = sending.ssrc.wrapping_add(0x1111);
        sending.sequence = sending.sequence.wrapping_add(20_000);
        sending.quiet_until = local_now_ns() + 200 * MS;
    }

    /// Restarts as [`Sender::restart`], sending from then on in another
    /// format.
    fn restart_in(&self, offset: u32, encoding: Encoding, payload_type: u8) {
        self.restart(offset);
        let mut sending = self.state.lock().unwrap();
        sending.encoding = encoding;
        sending.payload_type = payload_type;
    }

    /// Goes unheard for `ms`, carrying on meanwhile, as a sender does
    /// while the receiving machine sleeps.
    #[cfg(feature = "test-hooks")]
    fn unheard_for(&self, ms: i64) {
        self.state.lock().unwrap().unheard_until = local_now_ns() + ms * MS;
    }

    fn announce(&self, info: StreamInfo) {
        self.state.lock().unwrap().announced = Some(info);
    }
}

impl Drop for Sender {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

/// A receiving session for `info`, timed by a clock that reads this
/// machine's own (the sender's too), its description from SAP.
fn receive(info: &StreamInfo) -> ReceiveSession {
    let clock = Arc::new(SharedStreamClock::new());
    clock.publish(Some(ClockModel::fixed(0, 0)));
    ReceiveSession::start_timed_by(
        Ipv4Addr::LOCALHOST,
        info,
        clock,
        ReceiveOptions::default(),
        DescriptionSource::Sap {
            origin: IpAddr::V4(ORIGIN),
            session_id: info.session_id,
        },
    )
    .unwrap()
}

/// A mixer playing the session's stream, played block by block in real
/// time by [`Card::play_for`].
struct Card {
    mixer: Mixer,
    stats: Arc<PlayerStats>,
    /// Local time of the next block's start.
    next_ns: i64,
    played: Vec<f32>,
}

const BLOCK: usize = 480;
const BLOCK_NS: i64 = 10 * MS;
const AHEAD_NS: i64 = 10 * MS;

impl Card {
    fn new(session: &ReceiveSession) -> Card {
        let (commands, command_rx) = sync_channel(8);
        let (retired_tx, _retired) = sync_channel(8);
        // The retired-feed queue may go: nothing is removed.
        std::mem::forget(_retired);
        let mixer = Mixer::new(1, RATE, command_rx, retired_tx);
        let config = FeedConfig::new(
            session.reader(),
            session.clock(),
            session.media(),
            LinkOffset::fixed(RATE, 40 * 48),
            1,
            vec![Some(0)],
        );
        let mut state = feed_state(config, RATE, 1).unwrap();
        state.anchor_to(session.anchor());
        let stats = state.stats();
        commands
            .try_send(MixerCommand::Add(FeedId(0), state))
            .unwrap();
        std::mem::forget(commands);
        Card {
            mixer,
            stats,
            next_ns: local_now_ns(),
            played: Vec::new(),
        }
    }

    /// Plays blocks for `ms` of real time, each when it is due.
    fn play_for(&mut self, ms: i64) {
        let until = self.next_ns + ms * MS;
        let mut data = [0f32; BLOCK];
        while self.next_ns < until {
            let wait = self.next_ns - local_now_ns();
            if wait > 0 {
                std::thread::sleep(Duration::from_nanos(wait as u64));
            }
            #[cfg(feature = "test-hooks")]
            {
                let late = (local_now_ns() - self.next_ns).max(0);
                anyway_stream::judged::late_by(Duration::from_nanos(late as u64));
            }
            self.mixer
                .render(&mut data, self.next_ns + AHEAD_NS, AHEAD_NS);
            self.played.extend_from_slice(&data);
            self.next_ns += BLOCK_NS;
        }
    }

    fn resyncs(&self) -> u64 {
        self.stats.read().2
    }

    fn offset(&self) -> Option<(f64, u64)> {
        self.stats.offset()
    }

    /// The level of the last `ms` played.
    fn level(&self, ms: usize) -> f32 {
        let tail = &self.played[self.played.len() - ms * 48..];
        (tail.iter().map(|s| s * s).sum::<f32>() / tail.len() as f32).sqrt()
    }
}

/// A sleep faked in the process's record of sleeps is seen by every
/// session in the process: the tests that fake one run alone.
static SLEEPS: RwLock<()> = RwLock::new(());

fn events(session: &ReceiveSession, cursor: &mut u64) -> Vec<ReceiveEvent> {
    session.events(cursor)
}

/// (a) The sender restarts on a new offset and announces it 1.5 s later.
#[test]
fn a_sender_restarted_on_a_new_offset_is_waited_for_and_played_again() {
    let _alone = SLEEPS.read().unwrap_or_else(|e| e.into_inner());
    if !loopback_multicast() {
        return;
    }
    let info = stream(1, 25_004, 9_100_001, 1_000_000);
    let sender = Sender::start(&info);
    let session = receive(&info);
    let mut card = Card::new(&session);
    card.play_for(1000);
    assert!(card.level(100) > 0.3, "the tone plays before the restart");
    let delay = card.offset();
    assert_eq!(card.resyncs(), 0);

    let new_offset = 1_000_000u32.wrapping_add(SKEW);
    sender.restart(new_offset);
    // The packets are back after 200 ms, judged impossible 1 s later.
    card.play_for(1500);
    let held = card.stats.delivery();
    assert!(
        held.open.is_some_and(|open| open.waiting),
        "held while waiting: {held:?}"
    );
    assert_eq!(card.resyncs(), 0, "no resync while held");
    let mut fresh = info.clone();
    fresh.session_version = 2;
    fresh.media_clock_offset = Some(new_offset);
    sender.announce(fresh);
    card.play_for(300);
    // What arrived before the re-anchor was read with the old offset.
    session.take_transit();
    card.play_for(700);

    let mut cursor = 0;
    let seen = events(&session, &mut cursor);
    let sentences: Vec<String> = seen.iter().map(|e| e.to_string()).collect();
    assert!(
        matches!(seen.first(), Some(ReceiveEvent::SenderRestarted { .. })),
        "{sentences:#?}"
    );
    assert!(
        seen.iter().any(
            |e| matches!(e, ReceiveEvent::TimestampsImpossible { transit_ns }
                if (transit_ns.abs() - SKEW as i64 * 1_000_000_000 / RATE as i64).abs() < 2_000 * MS)
        ),
        "{sentences:#?}"
    );
    assert!(seen.contains(&ReceiveEvent::WaitingForDescription {
        from: SourceKind::Sap
    }));
    assert!(seen.contains(&ReceiveEvent::DescriptionChanged {
        from: 1_000_000,
        to: new_offset
    }));
    assert_eq!(
        seen.iter()
            .filter(
                |e| matches!(e, ReceiveEvent::Reanchored { offset, .. } if *offset == new_offset)
            )
            .count(),
        1,
        "{sentences:#?}"
    );
    assert_eq!(session.media().offset, new_offset);
    assert_eq!(session.ended(), None);

    assert_eq!(card.resyncs(), 1, "one resync, at the re-anchor");
    assert_eq!(card.offset(), delay, "the delay is as it was");
    assert!(card.level(300) > 0.3, "the tone plays again");
    let counts = card.stats.delivery();
    let waited = counts.silent_frames_for(SilenceCause::AwaitingDescription);
    // Held from the verdict (about 1.2 s after the restart) to the new
    // announcement (1.5 s after it, then up to 100 ms to be heard).
    assert!(
        (48 * 100..=48 * 800).contains(&waited),
        "{waited} frames waiting"
    );
    assert_eq!(
        counts.audio_frames + counts.silent_frames,
        counts.delivered_frames
    );
    let (earliest, latest) = session.take_transit().expect("transits");
    assert!(
        earliest.abs() < 48 * 50 && latest.abs() < 48 * 50,
        "transit {earliest}..{latest} frames"
    );
}

/// (b) The sender restarts on a new offset and keeps announcing the old.
#[test]
fn a_sender_restarted_with_no_new_description_is_held_quietly() {
    let _alone = SLEEPS.read().unwrap_or_else(|e| e.into_inner());
    if !loopback_multicast() {
        return;
    }
    let info = stream(2, 25_006, 9_100_002, 5_000);
    let sender = Sender::start(&info);
    let session = receive(&info);
    let mut card = Card::new(&session);
    card.play_for(800);
    let delay = card.offset();
    sender.restart(5_000u32.wrapping_add(SKEW));
    card.play_for(3000);

    let mut cursor = 0;
    let seen = events(&session, &mut cursor);
    let sentences: Vec<String> = seen.iter().map(|e| e.to_string()).collect();
    let count = |want: fn(&ReceiveEvent) -> bool| seen.iter().filter(|e| want(e)).count();
    assert_eq!(
        count(|e| matches!(e, ReceiveEvent::TimestampsImpossible { .. })),
        1,
        "{sentences:#?}"
    );
    assert_eq!(
        count(|e| matches!(e, ReceiveEvent::WaitingForDescription { .. })),
        1
    );
    assert_eq!(
        count(|e| matches!(e, ReceiveEvent::DescriptionUnchanged)),
        1,
        "{sentences:#?}"
    );
    assert_eq!(count(|e| matches!(e, ReceiveEvent::Reanchored { .. })), 0);
    assert_eq!(card.resyncs(), 0, "no resyncs while held");
    assert_eq!(card.offset(), delay, "the delay was not raised");
    let counts = card.stats.delivery();
    let open = counts.open.expect("silent still");
    assert!(open.waiting);
    // Held from the verdict, about 1.2 s after the restart, to the end, 1.8
    // s later: loosely, on a loaded machine.
    assert!(open.frames >= 48 * 500, "{} frames held", open.frames);
    assert!(card.level(500) == 0.0);
    assert_eq!(session.ended(), None);
}

/// (c) A description in another format, announced while the stream plays
/// well, is said and ignored; once the sender really restarts in it, its
/// packets refused as not of the format played by, it ends the session.
#[test]
fn a_sender_restarted_in_another_format_ends_the_session() {
    let _alone = SLEEPS.read().unwrap_or_else(|e| e.into_inner());
    if !loopback_multicast() {
        return;
    }
    let info = stream(3, 25_008, 9_100_003, 77);
    let sender = Sender::start(&info);
    let session = receive(&info);
    let mut card = Card::new(&session);
    card.play_for(600);
    let mut changed = info.clone();
    changed.session_version = 2;
    changed.encoding = Encoding::L16;
    sender.announce(changed.clone());
    card.play_for(600);
    let mut cursor = 0;
    let seen = events(&session, &mut cursor);
    assert_eq!(session.ended(), None, "{seen:?}");
    assert!(
        seen.iter()
            .any(|e| matches!(e, ReceiveEvent::ChangeIgnored { what }
            if what == "encoding L24 → L16")),
        "{seen:?}"
    );
    assert!(card.level(200) > 0.3, "still playing");

    changed.payload_type = 98;
    sender.restart_in(77u32.wrapping_add(SKEW), Encoding::L16, 98);
    changed.media_clock_offset = Some(77u32.wrapping_add(SKEW));
    sender.announce(changed);
    // Its packets refused, none taken: stopped a second after the last
    // one taken, the description asked for, and the next announcement
    // (100 ms apart here; about 1.1 s after the restart) ends it.
    let restarted = local_now_ns();
    let mut waited = 0;
    while session.ended().is_none() && waited < 3_000 {
        card.play_for(50);
        waited += 50;
    }
    let took_ms = (local_now_ns() - restarted) / MS;
    eprintln!("ended {took_ms} ms after the restart");
    assert!(
        (1_000..2_000).contains(&took_ms),
        "ended after {took_ms} ms"
    );
    let reason = session.ended().expect("the session ended");
    assert!(reason.contains("encoding L24 → L16"), "{reason}");
    let seen = events(&session, &mut cursor);
    assert!(seen
        .iter()
        .any(|e| matches!(e, ReceiveEvent::DescriptionRefused { .. })));
    assert_eq!(card.resyncs(), 0);
}

/// (d) The receiving machine sleeps 1.5 s while the sender carries on as
/// it was: the gap is the sleep's (no packet lost, no restart), the
/// silence is counted as the sleep's, and the tone plays again once the
/// timestamps are checked, with one resync.
#[cfg(feature = "test-hooks")]
#[test]
fn a_sleep_with_the_sender_unchanged_plays_again_with_nothing_lost() {
    let _alone = SLEEPS.write().unwrap_or_else(|e| e.into_inner());
    if !loopback_multicast() {
        return;
    }
    let info = stream(4, 25_010, 9_100_004, 4_242);
    let sender = Sender::start(&info);
    let session = receive(&info);
    let mut card = Card::new(&session);
    card.play_for(800);
    assert!(card.level(100) > 0.3, "the tone plays before the sleep");
    let delay = card.offset();
    sender.unheard_for(1_500);
    anyway_stream::sleep::monitor().fake_sleep_for_test(1_500 * MS);
    card.play_for(1_500);
    card.play_for(800);

    let mut cursor = 0;
    let seen = events(&session, &mut cursor);
    let sentences: Vec<String> = seen.iter().map(|e| e.to_string()).collect();
    assert!(
        matches!(seen.first(), Some(ReceiveEvent::Slept { .. })),
        "{sentences:#?}"
    );
    assert!(
        seen.iter()
            .any(|e| matches!(e, ReceiveEvent::CheckedAfterSleep { .. })),
        "{sentences:#?}"
    );
    assert!(
        !seen.iter().any(|e| matches!(
            e,
            ReceiveEvent::SenderRestarted { .. } | ReceiveEvent::TimestampsImpossible { .. }
        )),
        "{sentences:#?}"
    );
    let counts = session.counts();
    assert_eq!((counts.lost, counts.restarts()), (0, 0), "{counts:?}");
    assert!(
        (1_300..=1_600).contains(&counts.slept),
        "{} packets slept",
        counts.slept
    );
    assert!(card.level(300) > 0.3, "the tone plays again");
    assert_eq!(card.resyncs(), 1, "one resync, at the check");
    assert_eq!(card.offset(), delay, "the delay is as it was");
    let delivered = card.stats.delivery();
    let asleep = delivered.silent_frames_for(SilenceCause::Sleep);
    assert!(asleep >= 48 * 1_400, "{asleep} frames asleep");
    assert_eq!(delivered.silent_frames_for(SilenceCause::Missing), 0);
    assert_eq!(session.ended(), None);
}

/// (e) The receiving machine sleeps while the sender restarts on a new
/// offset: once checked, its timestamps are impossible, so it is held and
/// its description asked for at once, and the new offset is played.
#[cfg(feature = "test-hooks")]
#[test]
fn a_sleep_during_which_the_sender_restarted_recovers_through_the_restart_path() {
    let _alone = SLEEPS.write().unwrap_or_else(|e| e.into_inner());
    if !loopback_multicast() {
        return;
    }
    let info = stream(5, 25_012, 9_100_005, 31_337);
    let sender = Sender::start(&info);
    let session = receive(&info);
    let mut card = Card::new(&session);
    card.play_for(800);
    assert!(card.level(100) > 0.3, "the tone plays before the sleep");
    let new_offset = 31_337u32.wrapping_add(SKEW);
    sender.unheard_for(1_500);
    anyway_stream::sleep::monitor().fake_sleep_for_test(1_500 * MS);
    sender.restart(new_offset);
    let mut fresh = info.clone();
    fresh.session_version = 2;
    fresh.media_clock_offset = Some(new_offset);
    sender.announce(fresh);
    card.play_for(1_500);
    card.play_for(1_000);

    let mut cursor = 0;
    let seen = events(&session, &mut cursor);
    let sentences: Vec<String> = seen.iter().map(|e| e.to_string()).collect();
    assert!(
        matches!(seen.first(), Some(ReceiveEvent::Slept { .. })),
        "{sentences:#?}"
    );
    assert!(
        seen.iter()
            .any(|e| matches!(e, ReceiveEvent::Reanchored { offset, .. } if *offset == new_offset)),
        "{sentences:#?}"
    );
    assert_eq!(session.media().offset, new_offset);
    assert!(card.level(300) > 0.3, "the tone plays again");
    assert_eq!(session.counts().lost, 0);
    assert_eq!(session.ended(), None);
}

/// (f) The interface the stream is received on goes away for 2.5 s and
/// comes back (faked: its address reads as gone, and the stream goes
/// unheard meanwhile, as when the system drops the membership with the
/// interface; the sender carries on). The playout holds with silence of
/// its own cause, and when it is back the group is left and joined again
/// and the tone plays: nothing counted lost, no restart.
#[cfg(feature = "test-hooks")]
#[test]
fn an_interface_that_goes_away_and_comes_back_plays_again_with_nothing_lost() {
    anyway_stream::judged::judged(|| {
        let _alone = SLEEPS.write().unwrap_or_else(|e| e.into_inner());
        if !loopback_multicast() {
            return;
        }
        let info = stream(5, 25_012, 9_100_005, 5_151);
        let sender = Sender::start(&info);
        let session = receive(&info);
        let mut card = Card::new(&session);
        card.play_for(800);
        assert!(card.level(100) > 0.3, "the tone plays before");
        anyway_stream::link::set_away_for_test(Ipv4Addr::LOCALHOST, true);
        sender.unheard_for(2_500);
        card.play_for(2_500);
        anyway_stream::link::set_away_for_test(Ipv4Addr::LOCALHOST, false);
        card.play_for(2_000);
        drop(sender);

        let mut cursor = 0;
        let seen = events(&session, &mut cursor);
        let sentences: Vec<String> = seen.iter().map(|e| e.to_string()).collect();
        assert!(
            seen.iter()
                .any(|e| matches!(e, ReceiveEvent::InterfaceGone)),
            "{sentences:#?}"
        );
        assert!(
            seen.iter()
                .any(|e| matches!(e, ReceiveEvent::InterfaceBack { .. })),
            "{sentences:#?}"
        );
        let counts = session.counts();
        assert_eq!((counts.lost, counts.restarts()), (0, 0), "{counts:?}");
        assert!(counts.away > 1_000, "{counts:?}");
        assert!(card.level(300) > 0.3, "the tone plays again");
        let delivered = card.stats.delivery();
        let away = delivered.silent_frames_for(SilenceCause::InterfaceAway);
        assert!(away >= 48 * 1_000, "{away} frames away");
        // Until it is seen gone (two looks, up to 1.25 s), the stream's
        // silence is only missing: no more than that.
        let missing = delivered.silent_frames_for(SilenceCause::Missing);
        assert!(
            missing <= 48 * 1_250,
            "{missing} frames missing: {delivered:?}"
        );
        assert_eq!(session.ended(), None);
    });
}

/// (g) Another thread stalls in the middle of recording a sleep (a
/// recorder descheduled between its two steps): the receiving thread
/// does not wait for it without end. Packets keep being taken, none
/// lost, and none is timed while the record is open; once it closes,
/// they are timed again. (It gave way 64 times for each packet: on two
/// processors shared with four busy loops one such wait took 360 ms, and 1
/// packet of 500 was taken.)
#[cfg(feature = "test-hooks")]
#[test]
fn a_sleep_record_left_open_neither_stalls_receiving_nor_times_packets() {
    let _alone = SLEEPS.write().unwrap_or_else(|e| e.into_inner());
    if !loopback_multicast() {
        return;
    }
    let info = stream(7, 25_016, 9_100_007, 4_711);
    let sender = Sender::start(&info);
    let session = receive(&info);
    let mut card = Card::new(&session);
    card.play_for(800);
    assert!(card.level(100) > 0.3, "the tone plays before");
    assert!(session.take_transit().is_some(), "packets are timed before");
    let sent = || sender.sent.load(Ordering::Relaxed);
    let (before, sent_before) = (session.counts().packets, sent());
    anyway_stream::sleep::monitor().recording_for_test(true);
    // A packet already past the check when the record opened is let by.
    card.play_for(20);
    let _ = session.take_transit();
    card.play_for(480);
    let during = session.take_transit();
    let taken = session.counts().packets - before;
    anyway_stream::sleep::monitor().recording_for_test(false);
    // Of those that were sent, less what is on its way (50 ms).
    let sent = sent() - sent_before;
    assert!(sent > 100, "{sent} packets sent in 500 ms");
    assert!(taken + 50 >= sent, "{taken} packets taken of {sent} sent");
    assert_eq!(during, None, "no packet timed while the record is open");
    card.play_for(300);
    assert!(session.take_transit().is_some(), "timed again after");
    assert_eq!(session.counts().lost, 0);
    assert_eq!(session.ended(), None);
}

/// (h) One look at the system's addresses misses the interface (an
/// address taken off and put back in a reconfigure, under the quarter
/// second before it is looked for again): nothing is said, nothing left,
/// and the stream plays on with no silence of any cause.
#[cfg(feature = "test-hooks")]
#[test]
fn an_interface_missed_by_one_look_changes_nothing() {
    let _alone = SLEEPS.write().unwrap_or_else(|e| e.into_inner());
    if !loopback_multicast() {
        return;
    }
    let info = stream(8, 25_018, 9_100_008, 8_118);
    let _sender = Sender::start(&info);
    let session = receive(&info);
    let mut card = Card::new(&session);
    card.play_for(800);
    assert!(card.level(100) > 0.3, "the tone plays before");
    let before = card.stats.delivery();
    // Missing for 200 ms at a time, five times over 5 s: each window is
    // seen by one look at most (looks while in doubt are 250 ms apart).
    for _ in 0..5 {
        anyway_stream::link::set_away_for_test(Ipv4Addr::LOCALHOST, true);
        card.play_for(200);
        anyway_stream::link::set_away_for_test(Ipv4Addr::LOCALHOST, false);
        card.play_for(800);
    }

    let mut cursor = 0;
    let seen = events(&session, &mut cursor);
    let sentences: Vec<String> = seen.iter().map(|e| e.to_string()).collect();
    assert!(
        !seen.iter().any(|e| matches!(
            e,
            ReceiveEvent::InterfaceGone | ReceiveEvent::InterfaceBack { .. }
        )),
        "{sentences:#?}"
    );
    assert!(card.level(300) > 0.3, "the tone plays on");
    let delivered = card.stats.delivery();
    assert_eq!(delivered.silent_frames_for(SilenceCause::InterfaceAway), 0);
    assert_eq!(delivered.long_runs, before.long_runs, "{delivered:?}");
    assert_eq!(
        delivered.silent_frames_for(SilenceCause::Missing),
        before.silent_frames_for(SilenceCause::Missing),
        "{delivered:?}"
    );
    let counts = session.counts();
    assert_eq!((counts.lost, counts.away), (0, 0), "{counts:?}");
}
