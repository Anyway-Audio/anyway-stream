// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! A stream timed by a clock service is sent from a real-time thread too:
//! once the first packet has gone, `send_next` neither allocates nor
//! frees, and neither does reading the service's status with
//! `PtpService::try_status_snapshot`, which `send_next` does on every
//! packet, while another thread judges the clock's condition
//! (`ptp_condition::Watch`). And opening a session starts no thread of its own. After a
//! sleep (faked, during the wait for a packet, in the record of sleeps
//! the service and the session read) the session sends nothing, that packet included, until the
//! service serves again one generation on, holding without allocating,
//! then sends on.
//!
//! Built only with the `test-hooks` feature, ignored by default, and does
//! nothing unless `ANYWAY_STREAM_PTP_TESTS=1`, as `ptp_leader.rs`:
//!
//! `ANYWAY_STREAM_PTP_TESTS=1 cargo test -p anyway-stream --features test-hooks --test send_no_alloc_clock -- --ignored --nocapture`
//!
//! The clock service is `PtpService::start_for_test`, on loopback only,
//! on high ports and a multicast group of its own with a time to live of
//! 0, so nothing leaves this machine. It serves alone (it hears nothing
//! better, and says it is on a wired link, as loopback cannot say), which
//! takes a few seconds. The send session is not on TTL 0: it uses the
//! loopback interface with its multicast interface pinned to 127.0.0.1 and
//! the session's TTL of 32, so what it sends stays on this machine because
//! of the interface, not the TTL. The thread-name check reads
//! `/proc/self/task` and runs on Linux only; elsewhere the test says it
//! was skipped.

#[path = "../src/env_alias.rs"]
mod env_alias;

use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyway_stream::net::LinkKind;
use anyway_stream::proto::ptp::ClockIdentity;
use anyway_stream::ptp_condition::Watch;
use anyway_stream::ptp_service::{PtpConfig, PtpService, TestNetwork};
use anyway_stream::send_session::{SecondaryLeg, SendConfig, SendSession, Tone};

mod common;
use common::counted;

#[global_allocator]
static ALLOCATOR: common::Counting = common::Counting;

/// The names of this process's threads (Linux; `None` elsewhere).
fn thread_names() -> Option<Vec<String>> {
    let tasks = std::fs::read_dir("/proc/self/task").ok()?;
    Some(
        tasks
            .filter_map(|task| {
                let comm = task.ok()?.path().join("comm");
                Some(std::fs::read_to_string(comm).ok()?.trim().to_string())
            })
            .collect(),
    )
}

#[test]
#[ignore = "runs a PTP clock on loopback; set ANYWAY_STREAM_PTP_TESTS=1 and pass --ignored"]
fn sending_a_stream_with_a_clock_service_allocates_nothing_and_starts_no_thread() {
    if !env_alias::var("ANYWAY_STREAM_PTP_TESTS").is_ok_and(|v| v == "1") {
        eprintln!("skipped: set ANYWAY_STREAM_PTP_TESTS=1 to run");
        return;
    }
    let mut config = PtpConfig::serve_if_alone(0);
    config.identity = Some(ClockIdentity([0x10; 8]));
    let network = TestNetwork {
        group: Ipv4Addr::new(239, 255, 80, 2),
        event_port: 41930,
        general_port: 41931,
        link: Some(LinkKind::Wired),
    };
    let service = std::sync::Arc::new(
        PtpService::start_for_test(Ipv4Addr::LOCALHOST, config, network)
            .expect("the test clock starts"),
    );
    let until = Instant::now() + Duration::from_secs(20);
    while service.clock().is_none() {
        assert!(
            Instant::now() < until,
            "the test clock did not serve in 20 s"
        );
        std::thread::sleep(Duration::from_millis(50));
    }

    // Reading the status allocates nothing, and says what is so.
    let mut seen = None;
    let (allocations, frees) = counted(|| {
        for _ in 0..1_000 {
            seen = std::hint::black_box(service.try_status_snapshot()).or(seen);
        }
    });
    assert_eq!((allocations, frees), (0, 0));
    let status = seen.expect("a snapshot was read");
    assert!(status.serving && status.locked);
    assert_eq!(status.grandmaster, Some(ClockIdentity([0x10; 8])));
    assert_eq!(status.domain, 0);

    // Meanwhile somebody looks at the clock's condition all the time, as
    // `anyway ptp status`'s thread does four times a second: what follows is
    // none of its business.
    {
        let service = std::sync::Arc::downgrade(&service);
        std::thread::spawn(move || {
            let mut watch = None;
            while let Some(service) = service.upgrade() {
                let watch = watch.get_or_insert_with(|| Watch::new(&service));
                std::hint::black_box(watch.look(&service, None));
                std::thread::sleep(Duration::from_millis(1));
            }
        });
    }

    let mut config = SendConfig::new("no alloc clock test", 2);
    config.destination = Some(Ipv4Addr::new(239, 69, 250, 78));
    // Members of the stream's group and SAP's: on Windows a send on
    // loopback to a group no socket of the machine has joined fails
    // (WSAENETUNREACH; see send_session's
    // a_session_sends_on_loopback_to_a_heard_and_an_unheard_group).
    let _members = [
        anyway_stream::net::open_receiver(
            Ipv4Addr::new(239, 69, 250, 78),
            5004,
            Ipv4Addr::LOCALHOST,
            true,
        )
        .expect("a member on loopback"),
        anyway_stream::net::open_receiver(
            anyway_stream::proto::sap::MULTICAST,
            anyway_stream::proto::sap::PORT,
            Ipv4Addr::LOCALHOST,
            true,
        )
        .expect("a member of SAP's group on loopback"),
    ];
    let model = service.clock().expect("locked");
    let before = thread_names();
    let mut session = SendSession::open(Ipv4Addr::LOCALHOST, config, Some(service.clone()), model)
        .expect("a session opens with the clock service");
    // No thread of the session's own: none by the name the old one had
    // (the system keeps 15 characters of a name), and no more threads than
    // before.
    match (before, thread_names()) {
        (Some(before), Some(after)) => {
            assert!(
                !after.iter().any(|name| name.starts_with("anyway-grand")),
                "{after:?}"
            );
            assert_eq!(after.len(), before.len(), "{before:?} then {after:?}");
        }
        _ => eprintln!("skipped: the thread-name check needs /proc (Linux); not run here"),
    }

    session.set_time_scale_for_tests(1000);
    let mut tone = Tone::new(1000.0, -20.0, 48_000, 2);
    for _ in 0..20 {
        session.send_next(&mut tone);
    }
    let (sent, announced) = (session.sent(), session.announced());
    assert!(announced >= 1, "the stream has been announced");

    let (allocations, frees) = counted(|| {
        for _ in 0..1_500 {
            let sent = session.send_next(&mut tone);
            assert!(!sent.failed && !sent.resynced);
        }
    });
    let packets = session.sent() - sent;
    let announcements = session.announced() - announced;
    eprintln!(
        "with a clock service: {packets} packets, {announcements} announcements: \
         {allocations} allocations, {frees} frees"
    );
    assert!(packets >= 1_400, "{packets} packets");
    assert!(announcements >= 25, "{announcements} announcements");
    assert_eq!((allocations, frees), (0, 0));

    // The same on two legs (SMPTE ST 2022-7), the second on another
    // loopback address where there is one, with that leg failing as from a
    // gone interface for a while (so it goes away, looks for its address,
    // opens its sockets again, and comes back): neither allocates.
    two_legs_allocate_nothing(&service);

    // The machine sleeps during the wait for a packet (faked in the
    // record of sleeps the service and the session both read): that packet is not sent, nor any other until the service has
    // acted on the sleep and serves again, one generation on; then the
    // session sends on from the present. Holding allocates nothing.
    let generation = service.try_status_snapshot().unwrap().generation;
    let _ = SERVICE.set(service.clone());
    session.set_wait_for_test(waiting_and_sleeping);
    SLEEP_IN_NEXT_WAIT.store(true, Ordering::SeqCst);
    let (mut sent_while_held, mut resumed_after) = (0u64, 0u64);
    let started = Instant::now();
    let (allocations, frees) = counted(|| {
        while started.elapsed() < Duration::from_secs(15) {
            let before = session.sent();
            let sent = session.send_next(&mut tone);
            if session.resumes() == 0 {
                continue;
            }
            if sent.resynced {
                // Held, or timed afresh: nothing went out.
                sent_while_held += session.sent() - before;
            } else {
                assert!(!sent.failed);
                resumed_after += 1;
                if resumed_after >= 500 {
                    break;
                }
            }
        }
    });
    let held = session.held();
    let status = service.try_status_snapshot().unwrap();
    eprintln!(
        "after a sleep faked during a wait: held {held} packet times, sent {sent_while_held} \
         meanwhile, then {resumed_after} packets; {allocations} allocations, {frees} frees"
    );
    assert_eq!(session.resumes(), 1);
    assert_eq!(sent_while_held, 0);
    // A serving clock listens 6 s again: some holds, however slow the runner.
    assert!(held >= 10, "held only {held} packet times");
    assert_eq!(resumed_after, 500);
    assert!(status.serving && status.generation == generation + 1);
    assert_eq!((allocations, frees), (0, 0));
}

static SLEEP_IN_NEXT_WAIT: AtomicBool = AtomicBool::new(false);
/// The test's clock service, for the wait to fake a sleep in its record.
static SERVICE: std::sync::OnceLock<std::sync::Arc<PtpService>> = std::sync::OnceLock::new();

/// A packet's wait that "sleeps" once when asked: the record of sleeps the
/// service and the session read finds a second's sleep.
fn waiting_and_sleeping(until: i64) {
    anyway_stream::net::sleep_until(until);
    if SLEEP_IN_NEXT_WAIT.swap(false, Ordering::SeqCst) {
        if let Some(service) = SERVICE.get() {
            service.fake_sleep_for_test(1_000_000_000);
        }
    }
}

/// A two-leg session on the clock service sends, announces, follows the
/// clock and runs one leg's away, reopen and return without allocating.
fn two_legs_allocate_nothing(service: &std::sync::Arc<PtpService>) {
    let mut config = SendConfig::new("no alloc clock two legs", 2);
    config.destination = Some(Ipv4Addr::new(239, 69, 253, 22));
    let mut secondary = SecondaryLeg::new(if cfg!(target_os = "linux") {
        Ipv4Addr::new(127, 0, 0, 2)
    } else {
        Ipv4Addr::LOCALHOST
    });
    secondary.destination = Some(Ipv4Addr::new(239, 69, 253, 23));
    config.secondary = Some(secondary);
    // Members of both legs' groups (Windows; see the session above).
    let _members = [22, 23].map(|last| {
        anyway_stream::net::open_receiver(
            Ipv4Addr::new(239, 69, 253, last),
            5004,
            Ipv4Addr::LOCALHOST,
            true,
        )
        .expect("a member on loopback")
    });
    let model = service.clock().expect("locked");
    let mut session = SendSession::open(Ipv4Addr::LOCALHOST, config, Some(service.clone()), model)
        .expect("a two-leg session opens with the clock service");
    session.set_time_scale_for_tests(1000);
    session.set_reopen_time_scale_for_test(1000);
    let mut tone = Tone::new(1000.0, -20.0, 48_000, 2);
    for _ in 0..20 {
        session.send_next(&mut tone);
    }
    let (sent, announced) = (session.sent(), session.announced());
    let (allocations, frees) = counted(|| {
        for n in 0..1_500 {
            if n == 500 {
                session.fail_next_sends_on_leg_for_tests(1, 300);
            }
            let sent = session.send_next(&mut tone);
            assert!(!sent.failed && !sent.resynced, "packet {n}: {sent:?}");
        }
    });
    let packets = session.sent() - sent;
    let announcements = session.announced() - announced;
    eprintln!(
        "two legs with a clock service: {packets} packets, {announcements} announcements, \
         leg 1: {} failed, {} reopen tries; {allocations} allocations, {frees} frees",
        session.leg_failed(1),
        session.leg_reopen_attempts(1)
    );
    assert!(packets >= 1_400, "{packets} packets");
    assert!(announcements >= 25, "{announcements} announcements");
    assert_eq!(session.leg_failed(1), 300);
    assert_eq!(session.leg_failed(0), 0);
    assert!(
        session.leg_reopen_attempts(1) >= 1,
        "the failing leg reopened"
    );
    assert!(!session.leg_away(1), "back");
    assert_eq!((allocations, frees), (0, 0));
}
