// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The bridge's real-time thread, in steady state, neither allocates nor
//! frees: M-4 of the release gates. A bridge is started over the fake card
//! (feature `test-support`) on loopback with a feed and a send, the
//! bridge's own thread named by
//! [`anyway_card_bridge::on_real_time_thread`] to the counting allocator
//! below, and every allocation and free that thread makes is counted once
//! the bridge has warmed up: its first packets sent, its feed heard, its
//! card settled.
//!
//! What is run while it counts, a bridge for each of
//!
//! - the card's own clock (this machine's), and a PTP clock served on
//!   loopback (high ports, a group of its own, time to live 0: the
//!   library's `start_for_test`), the second only with
//!   `ANYWAY_STREAM_PTP_TESTS=1` and `--ignored`, as the library's own tests
//!   that run a PTP clock are;
//! - 48, 96 and 44.1 kHz;
//!
//! is a second of the stream heard and sent; the feed's stream falling
//! silent for a while and coming back; and the send's interface going away
//! (the library's `link::set_away_for_test`: its packets fail as from a
//! vanished interface, and it tries the sockets again each second) and
//! coming back. The main thread meanwhile makes its pass every 50 ms and
//! reads the engine's counters, and a thread of the test polls the state
//! as a host does.
//!
//! The window is about ten to fifteen seconds from a send's opening: it
//! takes in the SAP announcements of the first seconds, not the 30 s
//! cadence after them, which the library's `send_no_alloc.rs` covers
//! (the announcement schedule run a thousand times as fast). A feed's
//! recovery is run only where a feed is heard (a stream's clock, PTP): on
//! this machine's clock the feed is silent throughout.
//!
//! The resync path is inside the counted section as well: a pass on a
//! loaded machine that resyncs must allocate nothing either, so a late
//! pass cannot fail this test for the wrong reason. What is not counted is
//! what the main thread asks of the real-time thread (adding, removing and
//! replacing feeds and sends: the commands are carried out there, but what
//! they hand back is dropped on the main thread, see `rt`), which is why
//! the bridge's feed and send are added before the counting begins and the
//! stream's silence is the stream's own (no packets), not a removal.
//!
//! Nothing leaves loopback. The interface is the one
//! `ANYWAY_STREAM_TEST_INTERFACE` names, as the library's own socket tests take
//! it; else loopback.

#[path = "../src/env_alias.rs"]
mod env_alias;

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyway_card_bridge::fake::FakeHost;
use anyway_card_bridge::{
    on_real_time_thread, Bridge, BridgeConfig, Capacity, CardFormat, ClockPolicy, ClockState,
    FeedSpec, FeedState, Owned, SendSpec,
};
use anyway_stream::clock::{ClockModel, MediaClock};
use anyway_stream::net::{self, local_now_ns};
use anyway_stream::proto::ptp::ClockIdentity;
use anyway_stream::ptp_service::{PtpConfig, PtpService, TestNetwork};
use anyway_stream::send_session::{PacketSource, SendConfig, SendSession};

// ----------------------------------------------------------------- counting

thread_local! {
    /// Whether this thread is the bridge's real-time one.
    static REAL_TIME: Cell<bool> = const { Cell::new(false) };
}

/// Whether the real-time threads' allocations are being counted.
static COUNTING: AtomicBool = AtomicBool::new(false);
static ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);
static FREES: AtomicUsize = AtomicUsize::new(0);

struct Counting;

/// Adds one to `count` if this is a real-time thread and counting is on.
/// Never allocates: the cell needs no initialising, and a thread being
/// torn down is not counted.
fn count(count: &AtomicUsize) {
    if COUNTING.load(Ordering::Relaxed) && REAL_TIME.try_with(Cell::get).unwrap_or(false) {
        count.fetch_add(1, Ordering::Relaxed);
    }
}

// SAFETY: every call is passed on to the system allocator unchanged.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count(&ALLOCATIONS);
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        count(&FREES);
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        count(&ALLOCATIONS);
        count(&FREES);
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// Threads marked as real-time so far: a bridge's start must raise it.
static MARKED: AtomicUsize = AtomicUsize::new(0);

/// Called by the bridge's real-time thread as it begins.
fn this_is_the_real_time_thread() {
    MARKED.fetch_add(1, Ordering::SeqCst);
    REAL_TIME.with(|c| c.set(true));
}

/// One bridge at a time: the counts are the process's, and the interface
/// taken away is too.
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

/// Allocations and frees of the real-time threads while `work` runs.
fn counted(work: impl FnOnce()) -> (usize, usize) {
    let before = (
        ALLOCATIONS.load(Ordering::SeqCst),
        FREES.load(Ordering::SeqCst),
    );
    COUNTING.store(true, Ordering::SeqCst);
    work();
    COUNTING.store(false, Ordering::SeqCst);
    (
        ALLOCATIONS.load(Ordering::SeqCst) - before.0,
        FREES.load(Ordering::SeqCst) - before.1,
    )
}

// ------------------------------------------------------------------ helpers

fn interface() -> Ipv4Addr {
    match env_alias::var("ANYWAY_STREAM_TEST_INTERFACE") {
        Ok(text) => text.parse().unwrap_or_else(|_| {
            panic!("ANYWAY_STREAM_TEST_INTERFACE must be an IPv4 address, not {text:?}")
        }),
        Err(_) => Ipv4Addr::LOCALHOST,
    }
}

/// Waits until `done`, for up to `seconds`.
fn wait_until(what: &str, seconds: u64, mut done: impl FnMut() -> bool) {
    let give_up = Instant::now() + Duration::from_secs(seconds);
    while !done() {
        assert!(Instant::now() < give_up, "waited {seconds} s for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A port no socket on the interface has now.
fn free_port(interface: Ipv4Addr) -> u16 {
    std::net::UdpSocket::bind((interface, 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// A tone-like stream: any samples will do.
struct Numbered;

impl PacketSource for Numbered {
    fn fill(&mut self, frame: i64, _: &ClockModel, _: &MediaClock, samples: &mut [f32]) -> i64 {
        for (i, pair) in samples.as_chunks_mut::<2>().0.iter_mut().enumerate() {
            let phase = (frame + i as i64) % 96;
            let value = phase as f32 / 96.0 - 0.5;
            pair[0] = value * 0.5;
            pair[1] = -value * 0.5;
        }
        frame
    }
}

/// The packets of a feed's stream, sent from a thread of the test: it
/// stops sending (the stream falls silent) while `paused`.
struct Source {
    paused: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Source {
    fn start(mut session: SendSession) -> Source {
        let paused = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let thread = std::thread::spawn({
            let (paused, stop) = (paused.clone(), stop.clone());
            move || {
                while !stop.load(Ordering::Relaxed) {
                    if paused.load(Ordering::Relaxed) {
                        std::thread::sleep(Duration::from_millis(2));
                        continue;
                    }
                    session.send_next(&mut Numbered);
                }
                session.withdraw();
            }
        });
        Source {
            paused,
            stop,
            thread: Some(thread),
        }
    }

    fn pause(&self, paused: bool) {
        self.paused.store(paused, Ordering::Relaxed);
    }
}

impl Drop for Source {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Polls the bridge's state as a host does, until dropped.
struct Poller {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<u64>>,
}

impl Poller {
    fn start(bridge: &Arc<Bridge<FakeHost>>) -> Poller {
        let stop = Arc::new(AtomicBool::new(false));
        let thread = std::thread::spawn({
            let (bridge, stop) = (bridge.clone(), stop.clone());
            move || {
                let mut polls = 0;
                while !stop.load(Ordering::Relaxed) {
                    let state = bridge.state();
                    std::hint::black_box(&state);
                    polls += 1;
                    std::thread::sleep(Duration::from_millis(3));
                }
                polls
            }
        });
        Poller {
            stop,
            thread: Some(thread),
        }
    }

    fn finish(mut self) -> u64 {
        self.stop.store(true, Ordering::Relaxed);
        self.thread.take().unwrap().join().unwrap()
    }
}

/// The ways the card is timed.
#[derive(Clone)]
enum Timing {
    /// This machine's own clock. No stream is heard then (the bridge's
    /// rule: [`anyway_card_bridge::Silence::MacClock`]); the feed is on
    /// the bridge all the same, and silent.
    Local,
    /// The first stream's own clock, which is this machine's here.
    Stream,
    /// A PTP clock served on loopback by the library's test network.
    Ptp(Arc<PtpService>),
}

/// The packets a feed has had, and a send has sent, from the bridge's state.
fn packets(bridge: &Bridge<FakeHost>) -> (u64, u64, bool, bool) {
    let state = bridge.state();
    let feed = state.feeds.first().map(|(_, s)| s.clone());
    let (heard, feed_away) = match feed {
        Some(FeedState::Receiving {
            packets,
            interface_away,
            ..
        }) => (packets, interface_away),
        _ => (0, false),
    };
    let (sent, send_away) = state
        .sends
        .first()
        .map_or((0, false), |(_, s)| (s.packets, s.interface_away));
    (heard, sent, feed_away, send_away)
}

/// Runs one bridge at `rate` as the module's comment says, counting.
fn steady_state_allocates_nothing(rate: u32, timing: Timing, group: u8) {
    steady_state_allocates_nothing_on(rate, timing, group, false);
}

/// As [`steady_state_allocates_nothing`]; with `late_writes`, the card
/// writes its outputs late and stalls them every half second for 6 ms
/// (within its wait), so the engine's reads wait for them and its send is
/// put off ([`CardIo::output_wait`](anyway_card_bridge::line::CardIo::output_wait)).
fn steady_state_allocates_nothing_on(rate: u32, timing: Timing, group: u8, late_writes: bool) {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
    on_real_time_thread(this_is_the_real_time_thread);
    let lo = interface();
    let ptp = match &timing {
        Timing::Local | Timing::Stream => None,
        Timing::Ptp(service) => Some(service.clone()),
    };
    let hears = !matches!(timing, Timing::Local);
    // A card timed by a stream's clock has none to time a send by: its
    // sends wait (`Waiting::NoClock`).
    let sends = !matches!(timing, Timing::Stream);
    let format = CardFormat::new(rate, 1000).unwrap();
    let name = format!("No alloc {rate} {}", ptp.is_some());

    // The stream the feed hears: sent on loopback to a group of its own,
    // timed as the bridge's card is.
    let sap_member = net::open_receiver(
        anyway_stream::proto::sap::MULTICAST,
        anyway_stream::proto::sap::PORT,
        lo,
        true,
    )
    .expect("a member of SAP's group on loopback");
    let in_group = Ipv4Addr::new(239, 69, 212, group);
    let out_group = Ipv4Addr::new(239, 69, 213, group);
    let out_port = free_port(lo);
    let _out_member =
        net::open_receiver(out_group, out_port, lo, true).expect("a member of the send's group");
    let mut config = SendConfig::new(format!("{name} source"), 2);
    config.destination = Some(in_group);
    config.port = free_port(lo);
    config.sample_rate = rate;
    config.frames_per_packet = format.packet_frames();
    let (model, service) = match &ptp {
        Some(service) => (
            service.clock().expect("the PTP clock is locked"),
            Some(service.clone()),
        ),
        None => (
            ClockModel::fixed(local_now_ns(), net::system_tai_ns()),
            None,
        ),
    };
    let session = SendSession::open(lo, config, service, model).unwrap();
    let stream = session.stream().clone();
    let source = Source::start(session);

    let (host, card) = FakeHost::new();
    // Counts the card's outputs read by the engine: it is ticking.
    let played = Arc::new(AtomicU64::new(0));
    card.play_outputs({
        let played = played.clone();
        move |frame, channel| {
            played.fetch_add(1, Ordering::Relaxed);
            ((frame % 480) as f32 / 480.0 - 0.5) * 0.25 + channel as f32 * 0.01
        }
    });
    // The fake card's copy of every write is the fake's allocation, not
    // the engine's.
    card.record_inputs(false);
    // A lead the debug build of a loaded runner can keep to.
    card.set_timing(rate * 50 / 1000, rate / 1000);
    if late_writes {
        // A wait of 10 ms, writes 0.5 ms behind, stopped for 6 ms at the
        // start of each half second.
        let rate = u64::from(rate);
        card.write_outputs_late((rate / 100) as u32, rate / 2000, rate / 2, rate * 6 / 1000);
    }
    let mut owned = Owned::new(host);
    owned.set_channels(2, 2).unwrap();
    let policy = match timing {
        Timing::Local => ClockPolicy::Mac,
        Timing::Stream => ClockPolicy::StreamClock,
        Timing::Ptp(_) => ClockPolicy::ptp(None),
    };
    let mut bridge_config =
        BridgeConfig::new(lo, policy, Capacity::new(1, usize::from(sends)).unwrap());
    bridge_config.rate = rate;
    let marked = MARKED.load(Ordering::SeqCst);
    let bridge = match ptp {
        Some(service) => owned.start_with_ptp_service(bridge_config, service),
        None => owned.start(bridge_config),
    }
    .unwrap();
    let bridge = Arc::new(bridge);
    // The hook ran on the bridge's own real-time thread, so the counts
    // below are of that thread and not of nothing.
    wait_until("the bridge's real-time thread marked", 10, || {
        MARKED.load(Ordering::SeqCst) > marked
    });

    let mut feed = FeedSpec::new(format!("{name} source"), vec![Some(0), Some(1)]);
    feed.description = Some(stream);
    bridge.add_feed(feed).unwrap();
    let send = sends.then(|| {
        let mut send = SendSpec::new(&name, vec![0, 1]);
        send.destination = Some(out_group);
        send.port = out_port;
        bridge.add_send(send).unwrap()
    });
    // Warm up: the card settled, the stream heard, the send going.
    wait_until("the stream heard and the send sent", 40, || {
        let (heard, sent, _, _) = packets(&bridge);
        (heard >= 300 || !hears) && (sent >= 300 || !sends)
    });
    if let Some(send) = send {
        assert_eq!(bridge.send_description(send).unwrap().sample_rate, rate);
    }
    // The card, settled, is timed as the scenario says.
    wait_until("the card settled on its clock", 30, || {
        matches!(
            (&timing, bridge.state().clock),
            (Timing::Local, ClockState::Mac)
                | (Timing::Stream, ClockState::Stream { .. })
                | (Timing::Ptp(_), ClockState::Ptp { .. })
        )
    });
    std::thread::sleep(Duration::from_millis(500));
    let poller = Poller::start(&bridge);

    // Steady state: a second and a half of both.
    let (before_heard, before_sent, _, _) = packets(&bridge);
    let played_before = played.load(Ordering::Relaxed);
    let steady = counted(|| std::thread::sleep(Duration::from_millis(1_500)));
    // The engine ticked meanwhile: a tick reads a millisecond of outputs.
    let reads = played.load(Ordering::Relaxed) - played_before;
    assert!(
        reads > u64::from(rate) / 1000 * 2 * 500,
        "{rate} Hz: {reads} output samples read in 1.5 s"
    );
    let (heard, sent, _, _) = packets(&bridge);
    assert!(
        !hears || heard > before_heard + 300,
        "{rate} Hz: {heard} heard"
    );
    assert!(!sends || sent > before_sent + 300, "{rate} Hz: {sent} sent");
    assert_eq!(
        steady,
        (0, 0),
        "{rate} Hz: steady state, (allocations, frees)"
    );
    if late_writes {
        // The wait ran in that time: reads stopped short, the send was put
        // off.
        let state = bridge.state();
        assert!(
            state.output_short > 0 && state.sends_put_off > 0,
            "{rate} Hz: reads short {}, packets put off {}",
            state.output_short,
            state.sends_put_off
        );
    }

    // The feed's stream falls silent for a while and comes back.
    let silent_and_back = counted(|| {
        source.pause(true);
        std::thread::sleep(Duration::from_millis(1_500));
        let (silent_heard, _, _, _) = packets(&bridge);
        std::thread::sleep(Duration::from_millis(300));
        // Nothing more came.
        assert_eq!(
            packets(&bridge).0,
            silent_heard,
            "{rate} Hz: the stream is silent"
        );
        source.pause(false);
        let give_up = Instant::now() + Duration::from_secs(20);
        while hears && packets(&bridge).0 < silent_heard + 200 {
            assert!(
                Instant::now() < give_up,
                "{rate} Hz: the stream did not come back"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(500));
    });
    assert_eq!(
        silent_and_back,
        (0, 0),
        "{rate} Hz: a stream's silence and recovery, (allocations, frees)"
    );

    // The send's interface goes away, its sends fail and the sockets are
    // tried again each second, and it comes back.
    let away_and_back = counted(|| {
        anyway_stream::link::set_away_for_test(lo, true);
        let give_up = Instant::now() + Duration::from_secs(20);
        // The send's interface, or the feed's where there is no send.
        let away = |bridge: &Bridge<FakeHost>| {
            let (_, _, feed, send) = packets(bridge);
            if sends {
                send
            } else {
                feed
            }
        };
        while !away(&bridge) {
            assert!(
                Instant::now() < give_up,
                "{rate} Hz: nothing noticed the interface was away"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        // Long enough for the sockets to be tried again at least twice.
        std::thread::sleep(Duration::from_millis(2_500));
        anyway_stream::link::set_away_for_test(lo, false);
        let give_up = Instant::now() + Duration::from_secs(30);
        let (heard_away, sent_away, _, _) = packets(&bridge);
        loop {
            let (heard, sent, _, _) = packets(&bridge);
            if !away(&bridge)
                && (!sends || sent > sent_away + 200)
                && (!hears || heard > heard_away + 200)
            {
                break;
            }
            assert!(
                Instant::now() < give_up,
                "{rate} Hz: the send did not come back"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(500));
    });
    anyway_stream::link::set_away_for_test(lo, false);
    assert_eq!(
        away_and_back,
        (0, 0),
        "{rate} Hz: a send's interface away and back, (allocations, frees)"
    );

    let polls = poller.finish();
    assert!(polls > 100, "{polls} polls of the state");
    drop(source);
    drop(sap_member);
    let bridge = Arc::into_inner(bridge).expect("the poller is done with the bridge");
    assert_eq!(bridge.stop(), Ok(()));
}

#[test]
fn the_count_sees_what_it_should() {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
    // A thread that is not a real-time one is not counted; one that is,
    // is, with its frees.
    assert_eq!(
        counted(|| drop(std::hint::black_box(vec![0u8; 64]))),
        (0, 0)
    );
    let counts = std::thread::spawn(|| {
        this_is_the_real_time_thread();
        counted(|| drop(std::hint::black_box(vec![0u8; 64])))
    })
    .join()
    .unwrap();
    assert_eq!(counts, (1, 1));
}

#[test]
fn the_real_time_thread_allocates_nothing_on_this_machines_clock_at_48_96_and_44_1_khz() {
    for (rate, group) in [(48_000, 1), (96_000, 2), (44_100, 3)] {
        steady_state_allocates_nothing(rate, Timing::Local, group);
    }
}

#[test]
fn the_real_time_thread_allocates_nothing_waiting_for_a_cards_late_output_writes() {
    steady_state_allocates_nothing_on(48_000, Timing::Local, 7, true);
}

#[test]
fn the_real_time_thread_allocates_nothing_on_a_streams_clock_at_48_96_and_44_1_khz() {
    for (rate, group) in [(48_000, 4), (96_000, 5), (44_100, 6)] {
        steady_state_allocates_nothing(rate, Timing::Stream, group);
    }
}

/// The PTP clock served on loopback, on a group and ports of its own.
fn ptp_on_loopback() -> Arc<PtpService> {
    let mut config = PtpConfig::serve_if_alone(0);
    config.identity = Some(ClockIdentity([0x11; 8]));
    let network = TestNetwork {
        group: Ipv4Addr::new(239, 255, 80, 4),
        event_port: 41934,
        general_port: 41935,
        link: Some(anyway_stream::net::LinkKind::Wired),
    };
    let service = Arc::new(
        PtpService::start_for_test(Ipv4Addr::LOCALHOST, config, network)
            .expect("the test clock starts"),
    );
    wait_until("the test clock to serve", 30, || service.clock().is_some());
    service
}

#[test]
#[ignore = "runs a PTP clock on loopback; set ANYWAY_STREAM_PTP_TESTS=1 and pass --ignored"]
fn the_real_time_thread_allocates_nothing_on_a_ptp_clock_at_48_96_and_44_1_khz() {
    if !env_alias::var("ANYWAY_STREAM_PTP_TESTS").is_ok_and(|v| v == "1") {
        eprintln!("skipped: set ANYWAY_STREAM_PTP_TESTS=1 to run");
        return;
    }
    let service = ptp_on_loopback();
    for (rate, group) in [(48_000, 11), (96_000, 12), (44_100, 13)] {
        steady_state_allocates_nothing(rate, Timing::Ptp(service.clone()), group);
    }
}
