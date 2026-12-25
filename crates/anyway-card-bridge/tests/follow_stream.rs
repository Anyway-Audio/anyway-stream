// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! What a feed of the bridge does when its sender changes under it, over
//! real sockets on loopback and the fake card: the sender comes back on
//! another media clock offset, or another sender takes its group. The tests
//! that need a PTP clock serve one on loopback (high ports, a group of its
//! own) and are run as those of rt_no_alloc.rs are, with
//! `ANYWAY_STREAM_PTP_TESTS=1` and `--ignored`, in a network namespace.

use std::net::{Ipv4Addr, SocketAddrV4};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyway_card_bridge::fake::{FakeCardHandle, FakeHost};
use anyway_card_bridge::{
    Bridge, BridgeConfig, Capacity, ClockPolicy, ClockState, Event, FeedId, FeedSpec, FeedState,
    Owned, SendSpec, Silence, Told,
};
use anyway_stream::clock::{ClockModel, ClockSource, MediaClock};
use anyway_stream::net::{self, local_now_ns};
use anyway_stream::proto::pcm::Encoding;
use anyway_stream::proto::ptp::ClockIdentity;
use anyway_stream::proto::sdp::{RefClock, StreamInfo};
use anyway_stream::ptp_service::{PtpConfig, PtpService, TestNetwork};
use anyway_stream::sender::Packetizer;

const LO: Ipv4Addr = Ipv4Addr::LOCALHOST;
const RATE: u32 = 48_000;
const FRAMES: i64 = 48;

/// One PTP clock at a time: they have one group, ports and identity.
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

fn wait_until(what: &str, seconds: u64, mut done: impl FnMut() -> bool) {
    let give_up = Instant::now() + Duration::from_secs(seconds);
    while !done() {
        assert!(Instant::now() < give_up, "waited {seconds} s for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The PTP clock served on loopback, on a group and ports of its own.
fn ptp_on_loopback() -> Arc<PtpService> {
    let mut config = PtpConfig::serve_if_alone(0);
    config.identity = Some(ClockIdentity([0x11; 8]));
    let network = TestNetwork {
        group: Ipv4Addr::new(239, 255, 80, 9),
        event_port: 41944,
        general_port: 41945,
        link: Some(net::LinkKind::Wired),
    };
    let service = PtpService::start_for_test(LO, config, network).expect("the test clock starts");
    let service = Arc::new(service);
    wait_until("the test clock to serve", 30, || service.clock().is_some());
    service
}

/// A stream of a constant level, a packet a millisecond, sent from `from`
/// on `clock`'s time at the offset and with the identity given.
struct Sender {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Sender {
    fn start(
        clock: Arc<dyn ClockSource>,
        from: Ipv4Addr,
        to: SocketAddrV4,
        offset: u32,
        ssrc: u32,
        level: f32,
    ) -> Sender {
        let stop = Arc::new(AtomicBool::new(false));
        let thread = std::thread::spawn({
            let stop = stop.clone();
            move || {
                let socket = net::open_sender(from, 1, 0).unwrap();
                let media = MediaClock {
                    sample_rate: RATE,
                    offset,
                };
                let mut packets = Packetizer::new(97, Encoding::L24, 2, ssrc, ssrc as u16);
                let samples = [level; 2 * FRAMES as usize];
                let mut packet = Vec::new();
                let mut model = clock.clock().unwrap();
                let mut frame = media.frame(model.ptp_ns(local_now_ns())) / FRAMES * FRAMES;
                while !stop.load(Ordering::Relaxed) {
                    model = clock.clock().unwrap_or(model);
                    net::sleep_until(model.local_ns(media.ptp_ns(frame + FRAMES)));
                    packets.packet(media.timestamp(frame), &samples, &mut packet);
                    let _ = socket.send_to(&packet, to);
                    frame += FRAMES;
                }
            }
        });
        Sender {
            stop,
            thread: Some(thread),
        }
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

fn described(to: SocketAddrV4, ref_clock: RefClock, offset: u32, version: u64) -> StreamInfo {
    let sdp = format!(
        "v=0\r\no=- 7 {version} IN IP4 127.0.0.1\r\ns=Desk\r\nc=IN IP4 {}/1\r\nt=0 0\r\n\
         m=audio {} RTP/AVP 97\r\na=rtpmap:97 L24/48000/2\r\na=ptime:1\r\n\
         a=mediaclk:direct={offset}\r\n",
        to.ip(),
        to.port()
    );
    let sdp = anyway_stream::proto::sdp::Sdp::parse(&sdp).unwrap();
    let mut stream = sdp.streams().remove(0);
    stream.ref_clock = ref_clock;
    stream
}

/// A bridge on `policy` with one feed of `stream` from `sources` (none:
/// any), heard.
fn hearing(
    policy: ClockPolicy,
    ptp: Option<Arc<PtpService>>,
    stream: StreamInfo,
    sources: Vec<Ipv4Addr>,
) -> (Bridge<FakeHost>, FakeCardHandle, FeedId) {
    let (host, card) = FakeHost::new();
    // A lead the debug build of a loaded machine can keep to.
    card.set_timing(RATE * 50 / 1000, RATE / 1000);
    let mut owned = Owned::new(host);
    owned.set_channels(2, 2).unwrap();
    let config = BridgeConfig::new(LO, policy, Capacity::new(1, 0).unwrap());
    let bridge = match ptp {
        Some(service) => owned.start_with_ptp_service(config, service),
        None => owned.start(config),
    }
    .unwrap();
    let mut feed = FeedSpec::new("Desk", vec![Some(0), Some(1)]);
    feed.description = Some(stream);
    feed.sources = sources;
    let id = bridge.add_feed(feed).unwrap();
    wait_until("the stream heard", 40, || sounding(&card) > 0.9);
    bridge.events();
    (bridge, card, id)
}

/// The part of the frames written to the card in the next 200 ms that
/// have sound.
fn sounding(card: &FakeCardHandle) -> f64 {
    card.written_inputs();
    std::thread::sleep(Duration::from_millis(200));
    let (mut sound, mut all) = (0u32, 0u32);
    for (_, block) in card.written_inputs() {
        all += block.len() as u32;
        sound += block.iter().filter(|s| s.abs() > 0.01).count() as u32;
    }
    f64::from(sound) / f64::from(all.max(1))
}

fn told(bridge: &Bridge<FakeHost>) -> Vec<Told> {
    let events = bridge.events().into_iter();
    events
        .filter_map(|event| match event {
            Event::Told(told) => Some(told),
            _ => None,
        })
        .collect()
}

fn ptp_tests() -> bool {
    std::env::var("ANYWAY_STREAM_PTP_TESTS").is_ok_and(|v| v == "1")
}

/// A sender that comes back within the 5 s a feed waits for its packets, on
/// another offset, is heard again as soon as its new description is known;
/// until then the feed says why it is silent.
#[test]
#[ignore = "runs a PTP clock on loopback; set ANYWAY_STREAM_PTP_TESTS=1 and pass --ignored"]
fn a_sender_back_on_another_offset_is_heard_again() {
    if !ptp_tests() {
        eprintln!("skipped: set ANYWAY_STREAM_PTP_TESTS=1 to run");
        return;
    }
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
    let ptp = ptp_on_loopback();
    let clock: Arc<dyn ClockSource> = ptp.clone();
    let names = RefClock::Ptp {
        grandmaster: ClockIdentity([0x11; 8]),
        domain: 0,
    };
    for (n, offset) in [0u32, 1_000, 900_000_000, 900_000_000u32.wrapping_neg()]
        .into_iter()
        .enumerate()
    {
        let to = SocketAddrV4::new(Ipv4Addr::new(239, 69, 214, 1 + n as u8), 5004);
        let first = described(to, names.clone(), 5_000, 1);
        let sender = Sender::start(clock.clone(), LO, to, 5_000, 1, 0.25);
        let (bridge, card, id) =
            hearing(ClockPolicy::ptp(None), Some(ptp.clone()), first, Vec::new());

        drop(sender);
        std::thread::sleep(Duration::from_millis(1_500));
        let _sender = Sender::start(clock.clone(), LO, to, offset, 2, 0.25);
        if offset > 1_000 {
            // Not described yet: silent, and it says so.
            wait_until("the feed to say it is silent", 20, || {
                let state = bridge.state().feeds[0].1.clone();
                state == FeedState::Silent(Silence::AwaitingDescription)
            });
            let told = told(&bridge);
            assert!(
                told.iter().any(|t| matches!(
                    t,
                    Told::Silent { feed, silence: Silence::AwaitingDescription, .. } if *feed == id
                )),
                "{told:?}"
            );
        } else {
            std::thread::sleep(Duration::from_millis(300));
        }
        let new = described(to, names.clone(), offset, 2);
        bridge.remember_description(id, Some(new.clone())).unwrap();
        wait_until("the new stream heard", 40, || sounding(&card) > 0.9);
        let told = told(&bridge);
        assert!(
            told.iter().any(|t| matches!(
                t,
                Told::Receiving { feed, stream, .. } if *feed == id && *stream == new
            )),
            "offset {offset}: {told:?}"
        );
        assert!(matches!(
            bridge.state().feeds[0].1,
            FeedState::Receiving { .. }
        ));
        assert!(matches!(bridge.state().clock, ClockState::Ptp { .. }));
        bridge.stop().unwrap();
    }
}

/// Packets from an address the description's source filter does not name are
/// not played, whoever sends them to the stream's group; without a filter
/// they are, as before.
#[test]
fn only_the_sources_of_the_description_are_heard() {
    let other = Ipv4Addr::new(127, 0, 0, 2);
    if std::net::UdpSocket::bind((other, 0)).is_err() {
        // macOS has no second loopback address unless it is given one.
        eprintln!("skipped: no address {other}");
        return;
    }
    let clock: Arc<dyn ClockSource> = Arc::new(Machine(ClockModel::fixed(
        local_now_ns(),
        net::system_tai_ns(),
    )));
    for (n, sources) in [vec![LO], vec![]].into_iter().enumerate() {
        let to = SocketAddrV4::new(Ipv4Addr::new(239, 69, 214, 11 + n as u8), 5004);
        let stream = described(to, RefClock::Local, 0, 1);
        let wanted = Sender::start(clock.clone(), LO, to, 0, 1, 0.25);
        let (bridge, card, _id) = hearing(ClockPolicy::StreamClock, None, stream, sources.clone());
        // The wanted sender stops, and another on the group goes on.
        drop(wanted);
        let _other = Sender::start(clock.clone(), other, to, 0, 2, 0.25);
        std::thread::sleep(Duration::from_millis(1_500));
        match sources.is_empty() {
            false => {
                let sound = sounding(&card);
                assert_eq!(sound, 0.0, "the other sender's audio on the card");
            }
            true => wait_until("the other sender heard", 40, || sounding(&card) > 0.9),
        }
        bridge.stop().unwrap();
    }
}

/// This machine's clock.
struct Machine(ClockModel);

impl ClockSource for Machine {
    fn clock(&self) -> Option<ClockModel> {
        Some(self.0)
    }
    fn try_clock(&self) -> Option<Option<ClockModel>> {
        Some(Some(self.0))
    }
}

/// PTP that locks while many sends are open takes them all over together:
/// how long a stream is silent does not grow with their number.
#[test]
#[ignore = "runs a PTP clock on loopback; set ANYWAY_STREAM_PTP_TESTS=1 and pass --ignored"]
fn many_sends_are_taken_over_by_ptp_together() {
    const SENDS: usize = 32;
    if !ptp_tests() {
        eprintln!("skipped: set ANYWAY_STREAM_PTP_TESTS=1 to run");
        return;
    }
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
    let ptp = ptp_on_loopback();
    let (host, card) = FakeHost::new();
    card.set_timing(RATE * 50 / 1000, RATE / 1000);
    let mut owned = Owned::new(host);
    owned.set_channels(2, 2).unwrap();
    let capacity = Capacity::new(1, SENDS).unwrap();
    let config = BridgeConfig::new(LO, ClockPolicy::ptp_or_mac(None), capacity);
    let bridge = owned.start_with_ptp_service(config, ptp).unwrap();
    let group = |n: usize| Ipv4Addr::new(239, 69, 215, 1 + n as u8);
    // The longest time without a packet, of the first send and the last.
    let stop = Arc::new(AtomicBool::new(false));
    let gaps = [0, SENDS - 1].map(|n| {
        let socket = net::open_receiver(group(n), 5004, LO, true).unwrap();
        let wait = Some(Duration::from_millis(20));
        socket.set_read_timeout(wait).unwrap();
        let stop = stop.clone();
        std::thread::spawn(move || {
            let (mut last, mut longest) = (None::<Instant>, Duration::ZERO);
            let mut packet = [0; 2048];
            while !stop.load(Ordering::Relaxed) {
                if socket.recv(&mut packet).is_ok() {
                    let now = Instant::now();
                    longest = longest.max(last.map_or(Duration::ZERO, |last| now - last));
                    last = Some(now);
                }
            }
            longest
        })
    });
    for n in 0..SENDS {
        let mut send = SendSpec::new(format!("Send {n}"), vec![0, 1]);
        send.destination = Some(group(n));
        bridge.add_send(send).unwrap();
    }
    let mut events = Vec::new();
    wait_until("the sends taken over", 60, || {
        events.extend(told(&bridge));
        events.contains(&Told::SendsReopened)
    });
    std::thread::sleep(Duration::from_millis(500));
    stop.store(true, Ordering::Relaxed);
    let gaps = gaps.map(|gap| gap.join().unwrap());
    println!("measured: the longest gap of the first and the last of {SENDS} sends {gaps:?}");
    let began = Instant::now();
    bridge.stop().unwrap();
    println!("measured: stopped in {:?}", began.elapsed());
    // One by one they can't take less than 1,280 ms, on any machine.
    assert!(began.elapsed() < Duration::from_millis(1_200));
    assert!(gaps.iter().all(|gap| *gap < Duration::from_millis(1_200)));
}
