// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! A stream timed by a clock service is sent from a real-time thread too:
//! once the first packet has gone, `send_next` neither allocates nor
//! frees, and neither does reading the service's status with
//! `PtpService::try_status_snapshot`, which `send_next` does on every
//! packet. And opening a session starts no thread of its own. After a
//! sleep (faked with `PtpService::fake_sleep_for_test`) the session sends
//! nothing until the service serves again one generation on, holding
//! without allocating, then sends on.
//!
//! Built only with the `test-hooks` feature, ignored by default, and does
//! nothing unless `PARADISO_PTP_TESTS=1`, as `ptp_master.rs`:
//!
//! `PARADISO_PTP_TESTS=1 cargo test -p paradiso --features test-hooks --test send_no_alloc_clock -- --ignored --nocapture`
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

use std::net::Ipv4Addr;
use std::time::{Duration, Instant};

use paradiso::net::LinkKind;
use paradiso::proto::ptp::ClockIdentity;
use paradiso::ptp_service::{PtpConfig, PtpService, TestNetwork};
use paradiso::send_session::{SendConfig, SendSession, Tone};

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
#[ignore = "runs a PTP clock on loopback; set PARADISO_PTP_TESTS=1 and pass --ignored"]
fn sending_a_stream_with_a_clock_service_allocates_nothing_and_starts_no_thread() {
    if !std::env::var("PARADISO_PTP_TESTS").is_ok_and(|v| v == "1") {
        eprintln!("skipped: set PARADISO_PTP_TESTS=1 to run");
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

    let mut config = SendConfig::new("no alloc clock test", 2);
    config.destination = Some(Ipv4Addr::new(239, 69, 250, 78));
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
                !after.iter().any(|name| name.starts_with("paradiso-grand")),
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

    // The machine sleeps (faked: only the service is told): the session
    // sends nothing until the service serves again, one generation on,
    // then sends on from the present; and holding allocates nothing.
    let generation = service.try_status_snapshot().unwrap().generation;
    service.fake_sleep_for_test(1_000_000_000);
    let (mut held_sent, mut resumed_after) = (None, 0u64);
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
                assert_eq!(session.sent(), before);
                held_sent.get_or_insert(before);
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
        "after a faked sleep: held {held} packet times, then {resumed_after} packets; \
         {allocations} allocations, {frees} frees"
    );
    assert_eq!(session.resumes(), 1);
    assert!(held >= 5_000, "held only {held} packet times");
    assert_eq!(resumed_after, 500);
    assert!(status.serving && status.generation == generation + 1);
    assert_eq!((allocations, frees), (0, 0));
}
