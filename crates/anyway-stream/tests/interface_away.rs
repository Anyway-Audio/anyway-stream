// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! A stream sent and received on loopback while the interface "goes away"
//! and comes back, by the test hook `anyway_stream::link::set_away_for_test`:
//! the hook makes the interface's address read as gone and its sends fail
//! as from a vanished interface. The receive, once two looks have missed
//! the address, holds; back, it leaves and joins the stream's group again
//! by itself. The hook does not stop delivery: the gap is the sender's,
//! which holds while its sends fail.
//!
//! What only a real adapter pulled and put back can show: that the system
//! drops the memberships, which errors its sends give, and that the
//! address list changes as the hook pretends (see `anyway_stream::link`).
//!
//! Loopback only, whatever `ANYWAY_STREAM_TEST_INTERFACE` says: the hook is for
//! the whole process, and this test sends audio and announcements.

use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyway_stream::anchor::ReceiveEvent;
use anyway_stream::clock::ClockModel;
use anyway_stream::link;
use anyway_stream::net;
use anyway_stream::receive_session::{ReceiveOptions, ReceiveSession};
use anyway_stream::send_session::{SendConfig, SendSession, Tone};

mod common;
use common::{counted, Counting};

/// The hook is the whole process's, one address at a time: the tests
/// here take turns.
fn one_at_a_time() -> MutexGuard<'static, ()> {
    static TURN: Mutex<()> = Mutex::new(());
    TURN.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn loopback_multicast() -> bool {
    let group = Ipv4Addr::new(239, 69, 250, 251);
    let Ok(listener) = net::open_receiver(group, 0, Ipv4Addr::LOCALHOST, true) else {
        return false;
    };
    let Ok(port) = listener.local_addr().map(|address| address.port()) else {
        return false;
    };
    let Ok(sender) = net::open_sender(Ipv4Addr::LOCALHOST, 0, 0) else {
        return false;
    };
    let mut buf = [0u8; 16];
    let until = Instant::now() + Duration::from_secs(1);
    while Instant::now() < until {
        let _ = sender.send_to(b"probe", (group, port));
        if listener.recv(&mut buf).is_ok_and(|length| length == 5) {
            return true;
        }
    }
    false
}

/// Sends for `ms` milliseconds, paced as the stream is.
fn send_for(session: &mut SendSession, tone: &mut Tone, ms: u64) {
    let until = Instant::now() + Duration::from_millis(ms);
    while Instant::now() < until {
        session.send_next(tone);
    }
}

#[test]
fn a_stream_held_while_its_interface_is_away_comes_back_by_itself_with_nothing_lost() {
    let _turn = one_at_a_time();
    if !loopback_multicast() {
        eprintln!("no multicast on loopback here: skipped");
        return;
    }
    let interface = Ipv4Addr::LOCALHOST;
    let mut config = SendConfig::new("interface away", 2);
    config.destination = Some(Ipv4Addr::new(239, 69, 250, 81));
    let model = ClockModel::fixed(net::local_now_ns(), 1_797_000_000_000_000_000);
    let mut sender = SendSession::open(interface, config, None, model).unwrap();
    let mut tone = Tone::new(1000.0, -20.0, 48_000, 2);
    let options = {
        let mut options = ReceiveOptions::default();
        options.stream_clock = true;
        options
    };
    let receiver = ReceiveSession::start(interface, sender.stream(), None, options).unwrap();
    let anchor = receiver.anchor();
    send_for(&mut sender, &mut tone, 1_000);
    let before = receiver.counts();
    assert!(before.packets > 500, "{before:?}");

    // Gone for 3 s: the sender holds, the receive is told within a second.
    link::set_away_for_test(interface, true);
    send_for(&mut sender, &mut tone, 1_500);
    assert!(sender.interface_away());
    assert!(anchor.away(), "the playout holds while away");
    send_for(&mut sender, &mut tone, 1_500);
    let announced = sender.announced();
    link::set_away_for_test(interface, false);
    send_for(&mut sender, &mut tone, 2_000);

    assert!(!sender.interface_away());
    assert_eq!(sender.away_times(), 1);
    // The old sockets worked again: none opened anew.
    assert_eq!(sender.reopen_attempts(), 0);
    // About 3000 packets of 1 ms held, give or take a busy machine.
    let held = sender.away_packets();
    assert!((2_500..=3_100).contains(&held), "{held} held");
    // Announced again as soon as it was back.
    assert!(sender.announced() > announced);
    assert!(!anchor.away());
    let mut cursor = 0;
    let events = receiver.events(&mut cursor);
    assert!(events.contains(&ReceiveEvent::InterfaceGone), "{events:?}");
    let away_ns = events.iter().find_map(|event| match event {
        ReceiveEvent::InterfaceBack { away_ns } => Some(*away_ns),
        _ => None,
    });
    let away_ns = away_ns.unwrap_or_else(|| panic!("never back: {events:?}"));
    assert!(
        (1_000_000_000..5_000_000_000).contains(&away_ns),
        "{away_ns}"
    );
    let counts = receiver.counts();
    // What was not heard is the interface's, not loss, and the stream
    // carried on: no restart.
    assert_eq!(counts.lost, 0, "{counts:?}");
    assert!(counts.away >= held, "{counts:?}");
    assert_eq!(counts.restarts(), 0, "{counts:?}");
    assert!(counts.packets > before.packets + 1_000, "{counts:?}");
}

/// Counts the datagrams that reach `group:port` on loopback, on a thread
/// of its own, until dropped.
struct Heard {
    count: Arc<AtomicU64>,
    /// Each packet's RTP sequence number and timestamp.
    stamps: Arc<Mutex<Vec<(u16, u32)>>>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Heard {
    fn start(group: Ipv4Addr, port: u16) -> Heard {
        let socket = net::open_receiver(group, port, Ipv4Addr::LOCALHOST, true).unwrap();
        let (count, stop) = (
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicBool::new(false)),
        );
        let stamps = Arc::new(Mutex::new(Vec::new()));
        let thread = {
            let (count, stop, stamps) = (count.clone(), stop.clone(), stamps.clone());
            std::thread::spawn(move || {
                let mut buf = [0u8; 2048];
                while !stop.load(Ordering::Relaxed) {
                    if let Ok(length) = socket.recv(&mut buf) {
                        if length >= 12 {
                            let sequence = u16::from_be_bytes([buf[2], buf[3]]);
                            let timestamp = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
                            stamps.lock().unwrap().push((sequence, timestamp));
                        }
                        count.fetch_add(1, Ordering::Relaxed);
                    }
                }
            })
        };
        Heard {
            count,
            stamps,
            stop,
            thread: Some(thread),
        }
    }

    fn count(&self) -> u64 {
        self.count.load(Ordering::Relaxed)
    }

    /// The jumps in sequence number between packets heard one after the
    /// other, past one; each packet's timestamp is 48 frames on from the
    /// one before for each number it is on, gap or none.
    fn jumps(&self) -> Vec<u16> {
        let stamps = self.stamps.lock().unwrap();
        let mut jumps = Vec::new();
        for pair in stamps.windows(2) {
            let ((s0, t0), (s1, t1)) = (pair[0], pair[1]);
            let numbers = s1.wrapping_sub(s0);
            assert_eq!(
                t1.wrapping_sub(t0),
                48 * u32::from(numbers),
                "timestamps keep step with sequence numbers"
            );
            if numbers != 1 {
                jumps.push(numbers);
            }
        }
        jumps
    }
}

impl Drop for Heard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// A session on loopback whose sockets break when the interface is taken
/// away (as a socket bound to an unplugged adapter's address may on
/// macOS), sending to `group:port`.
fn breaking_sender(name: &str, group: Ipv4Addr, port: u16) -> SendSession {
    let mut config = SendConfig::new(name, 2);
    config.destination = Some(group);
    config.port = port;
    let model = ClockModel::fixed(net::local_now_ns(), 1_797_000_000_000_000_000);
    let mut sender = SendSession::open(Ipv4Addr::LOCALHOST, config, None, model).unwrap();
    sender.keep_sockets_broken_after_away_for_test();
    sender
}

#[test]
fn a_send_whose_sockets_broke_while_away_opens_them_again_when_back() {
    let _turn = one_at_a_time();
    if !loopback_multicast() {
        eprintln!("no multicast on loopback here: skipped");
        return;
    }
    let (group, port) = (Ipv4Addr::new(239, 69, 250, 82), 47382);
    let heard = Heard::start(group, port);
    let mut sender = breaking_sender("reopen", group, port);
    let mut tone = Tone::new(1000.0, -20.0, 48_000, 2);
    send_for(&mut sender, &mut tone, 300);
    assert!(heard.count() > 150, "{} heard before", heard.count());

    link::set_away_for_test(Ipv4Addr::LOCALHOST, true);
    send_for(&mut sender, &mut tone, 1_500);
    assert!(sender.interface_away());
    link::set_away_for_test(Ipv4Addr::LOCALHOST, false);
    // Looked for at most a second after it is back, the old sockets
    // given a second more, then opened again.
    send_for(&mut sender, &mut tone, 2_800);
    assert!(!sender.interface_away(), "still away once back");
    let before = heard.count();
    send_for(&mut sender, &mut tone, 500);
    std::thread::sleep(Duration::from_millis(50));
    let after = heard.count() - before;
    assert!(after > 300, "{after} heard in 0.5 s once back");
    // The stream kept its time: one gap in the numbers, the packets held
    // (counted by the session as not sent), and its timestamps with them.
    let jumps = heard.jumps();
    assert_eq!(jumps.len(), 1, "{jumps:?}");
    assert_eq!(u64::from(jumps[0]) - 1, sender.away_packets(), "{jumps:?}");
    // Opened again once, at the first look that found the address.
    // Once (twice at most, should a busy machine delay the new sockets'
    // first send past the next try).
    assert!(
        (1..=2).contains(&sender.reopen_attempts()),
        "{}",
        sender.reopen_attempts()
    );
    assert_eq!(sender.reopen_failures(), 0);
    assert_eq!(sender.reopen_failure(), None);
    assert_eq!(sender.away_times(), 1);
}

#[test]
fn a_reopen_that_fails_is_tried_again_after_one_two_and_four_seconds_until_it_works() {
    let _turn = one_at_a_time();
    if !loopback_multicast() {
        eprintln!("no multicast on loopback here: skipped");
        return;
    }
    let (group, port) = (Ipv4Addr::new(239, 69, 250, 83), 47383);
    let heard = Heard::start(group, port);
    let mut sender = breaking_sender("reopen retried", group, port);
    // A hundred times as fast: the look for the address every 10 ms, the
    // tries after 10, 20 and 40 ms.
    sender.set_reopen_time_scale_for_test(100);
    let mut tone = Tone::new(1000.0, -20.0, 48_000, 2);
    send_for(&mut sender, &mut tone, 200);

    link::set_away_for_test(Ipv4Addr::LOCALHOST, true);
    send_for(&mut sender, &mut tone, 200);
    assert!(sender.interface_away());
    // Away, the address missing: not tried at all.
    assert_eq!(sender.reopen_attempts(), 0);
    sender.fail_next_reopens_for_test(3);
    link::set_away_for_test(Ipv4Addr::LOCALHOST, false);

    // Tried at once, then the waits: none before the first wait is over.
    let mut tried_at = Vec::new();
    let began = Instant::now();
    while sender.interface_away() && began.elapsed() < Duration::from_secs(5) {
        let attempts = sender.reopen_attempts();
        sender.send_next(&mut tone);
        if sender.reopen_attempts() > attempts {
            tried_at.push(began.elapsed());
            if sender.reopen_failures() < 3 {
                assert!(sender.interface_away(), "away while the tries fail");
                let failure = sender.reopen_failure().expect("why it failed is kept");
                assert!(failure.contains("again failed"), "{failure}");
            }
        }
    }
    assert!(
        !sender.interface_away(),
        "never back: tried at {tried_at:?}"
    );
    assert_eq!(sender.reopen_attempts(), 4, "{tried_at:?}");
    assert_eq!(sender.reopen_failures(), 3);
    assert_eq!(sender.reopen_failure(), None);
    // The gaps between tries: 10, 20, 40 ms, give or take a packet (each
    // try follows a send, 1 ms apart).
    let gaps: Vec<Duration> = tried_at.windows(2).map(|w| w[1] - w[0]).collect();
    assert_eq!(gaps.len(), 3, "{gaps:?}");
    for (gap, wanted) in gaps.iter().zip([10, 20, 40]) {
        let wanted = Duration::from_millis(wanted);
        assert!(
            *gap + Duration::from_millis(2) >= wanted && *gap < wanted + Duration::from_millis(100),
            "gaps {gaps:?}"
        );
    }
    let before = heard.count();
    send_for(&mut sender, &mut tone, 300);
    std::thread::sleep(Duration::from_millis(50));
    assert!(heard.count() - before > 200, "packets flow again");
}

#[test]
fn a_send_dropped_while_its_reopens_fail_ends_at_once() {
    let _turn = one_at_a_time();
    if !loopback_multicast() {
        eprintln!("no multicast on loopback here: skipped");
        return;
    }
    let (group, port) = (Ipv4Addr::new(239, 69, 250, 84), 47384);
    let mut sender = breaking_sender("reopen dropped", group, port);
    sender.set_reopen_time_scale_for_test(100);
    let mut tone = Tone::new(1000.0, -20.0, 48_000, 2);
    send_for(&mut sender, &mut tone, 200);
    link::set_away_for_test(Ipv4Addr::LOCALHOST, true);
    send_for(&mut sender, &mut tone, 200);
    sender.fail_next_reopens_for_test(u32::MAX);
    link::set_away_for_test(Ipv4Addr::LOCALHOST, false);
    // The tries come within a few tens of ms, but a busy machine can take
    // most of that from this thread.
    let began = Instant::now();
    while sender.reopen_failures() < 2 && began.elapsed() < Duration::from_secs(5) {
        sender.send_next(&mut tone);
    }
    assert!(sender.interface_away());
    assert!(
        sender.reopen_failures() >= 2,
        "{}",
        sender.reopen_failures()
    );
    // Dropped mid-retry: the session has no thread of its own, so
    // nothing tries after this; its withdrawal goes on the sockets it
    // has, and the drop must not panic.
    drop(sender);
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

#[test]
fn opening_the_sockets_again_allocates_nothing() {
    let _turn = one_at_a_time();
    if !loopback_multicast() {
        eprintln!("no multicast on loopback here: skipped");
        return;
    }
    let (group, port) = (Ipv4Addr::new(239, 69, 250, 85), 47385);
    // A member of the group: on Windows a send on loopback to a group no
    // socket of the machine has joined fails with WSAENETUNREACH, which
    // is read as the interface gone, and the session would open its
    // sockets again for that, not only for the reopens counted here.
    let _heard = Heard::start(group, port);
    let mut sender = breaking_sender("reopen no alloc", group, port);
    sender.set_reopen_time_scale_for_test(100);
    let mut tone = Tone::new(1000.0, -20.0, 48_000, 2);
    send_for(&mut sender, &mut tone, 200);
    link::set_away_for_test(Ipv4Addr::LOCALHOST, true);
    send_for(&mut sender, &mut tone, 100);
    sender.fail_next_reopens_for_test(2);
    link::set_away_for_test(Ipv4Addr::LOCALHOST, false);
    let (allocations, frees) = counted(|| {
        for _ in 0..300 {
            sender.send_next(&mut tone);
        }
    });
    assert_eq!(sender.reopen_attempts(), 3);
    assert!(!sender.interface_away());
    assert_eq!((allocations, frees), (0, 0));
}

/// Waits up to `seconds` for `done`, checking `meanwhile` at each look.
fn wait_for(seconds: u64, mut done: impl FnMut() -> bool, mut meanwhile: impl FnMut()) -> bool {
    let until = Instant::now() + Duration::from_secs(seconds);
    while Instant::now() < until {
        if done() {
            return true;
        }
        meanwhile();
        std::thread::sleep(Duration::from_millis(1));
    }
    done()
}

/// A PTP clock on loopback (following only: it serves nothing, and its
/// multicast has a time to live of 0) whose interface goes away and comes
/// back: its groups are joined again and its sockets' sending interface
/// set again, and a setting that fails is tried again after 1, 2 and 4 s
/// (here a hundred times as fast), away meanwhile.
#[test]
fn a_clock_sets_its_sending_interface_again_when_back_and_tries_again_until_it_works() {
    use anyway_stream::net::LinkKind;
    use anyway_stream::ptp_service::{PtpConfig, PtpService, TestNetwork};
    let _turn = one_at_a_time();
    if !loopback_multicast() {
        eprintln!("no multicast on loopback here: skipped");
        return;
    }
    let network = TestNetwork {
        group: Ipv4Addr::new(239, 255, 80, 77),
        event_port: 41960,
        general_port: 41961,
        link: Some(LinkKind::Wired),
    };
    let service = PtpService::start_for_test(Ipv4Addr::LOCALHOST, PtpConfig::follow(0), network)
        .expect("a test clock starts on loopback");
    service.set_reset_time_scale_for_test(100);
    service.fail_next_interface_resets_for_test(3);

    link::set_away_for_test(Ipv4Addr::LOCALHOST, true);
    assert!(
        wait_for(4, || service.interface_away(), || {}),
        "never away"
    );
    assert_eq!(service.interface_resets(), 0, "nothing set while away");
    // Away is said with the first port's group that sees it. Each looks once a second, and once
    // more before it believes it: back sooner than that, the other never saw it go.
    std::thread::sleep(2 * Duration::from_nanos((link::CHECK_NS + link::CONFIRM_NS) as u64));
    link::set_away_for_test(Ipv4Addr::LOCALHOST, false);
    let mut away_while_failing = true;
    let back = wait_for(
        5,
        || !service.interface_away(),
        || {
            // Away is said ended only after the try that worked is
            // counted: read in the other order here.
            let away = service.interface_away();
            if !away && service.interface_resets() < 4 {
                away_while_failing = false;
            }
        },
    );
    assert!(back, "never back: {} tries", service.interface_resets());
    assert!(away_while_failing, "away while the settings fail");
    assert_eq!(service.interface_resets(), 4);
    assert_eq!(service.interface_reset_failures(), 3);
    assert_eq!(service.interface_rejoins(), 2, "both ports' groups");

    // Away and back again with every setting failing: dropped while it
    // tries, it ends at once.
    service.fail_next_interface_resets_for_test(u32::MAX);
    link::set_away_for_test(Ipv4Addr::LOCALHOST, true);
    assert!(
        wait_for(4, || service.interface_away(), || {}),
        "never away"
    );
    link::set_away_for_test(Ipv4Addr::LOCALHOST, false);
    assert!(
        wait_for(5, || service.interface_reset_failures() >= 6, || {}),
        "not tried again"
    );
    assert!(service.interface_away(), "away while it fails");
    // Dropped mid-retry: its threads are told to stop; the drop must not
    // panic or wait on a retry.
    drop(service);
}
