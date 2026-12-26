// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Two processes on one machine, one serving PTP time and one following
//! it, through `PtpService` on real sockets: this test binary runs itself
//! again as the serving child (`serving_child`).
//!
//! Built only with the `test-hooks` feature, ignored by default, and each
//! test does nothing unless `ANYWAY_STREAM_PTP_TESTS=1`:
//!
//! `ANYWAY_STREAM_PTP_TESTS=1 cargo test -p anyway-stream --features test-hooks --test ptp_master -- --ignored --nocapture`
//!
//! On a busy machine add `--release`, as CI does on Linux: without it, reading
//! 60 subframes of AES3 takes longer than the 125 µs between two packets.
//!
//! With `ANYWAY_STREAM_PTP_TESTS=1` a test fails, never skips, if the two
//! processes cannot hear each other (no loopback multicast, say).
//!
//! By default they run on loopback (127.0.0.1), on high ports and a
//! multicast group of their own with a time to live of 0, so nothing
//! leaves this machine and no privilege is needed. Never on a real network
//! by default: a clock serving there disturbs every PTP device on it.
//! - `ANYWAY_STREAM_PTP_TEST_INTERFACE=<address>` runs them on another
//!   interface, refused unless `ANYWAY_STREAM_PTP_TEST_ALLOW_NETWORK=1` too.
//! - `ANYWAY_STREAM_PTP_TEST_PTP_PORTS=1` uses PTP's own group and ports (319
//!   and 320), which need privilege (on Linux, `cap_net_bind_service` on
//!   this test binary).
//!
//! Each process reports its clock against the system's monotonic clock
//! (on Linux the local clock's origin is per process), so the two can be
//! compared at one instant.

#[path = "../src/env_alias.rs"]
mod env_alias;

use std::io::{BufRead, BufReader};
use std::net::{Ipv4Addr, SocketAddrV4};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyway_stream::clock::ClockModel;
use anyway_stream::net::{local_now_ns, LinkKind};
use anyway_stream::ordinary_clock::{PtpEvent, Role};
use anyway_stream::proto::ptp::ClockIdentity;
use anyway_stream::ptp_service::{PtpConfig, PtpProfile, PtpService, TestNetwork};

const CHILD: &str = "ANYWAY_STREAM_PTP_CHILD";
/// Better (lower) than any identity the parent takes.
const SERVER: u8 = 0x10;
const FOLLOWER: u8 = 0xe0;
const SECOND: i64 = 1_000_000_000;

fn enabled() -> bool {
    let on = env_alias::var("ANYWAY_STREAM_PTP_TESTS").is_ok_and(|v| v == "1");
    if !on {
        eprintln!("skipped: set ANYWAY_STREAM_PTP_TESTS=1 to run");
    }
    on
}

/// The interface and network the tests run on, with ports from `base`.
/// Refuses ports that another test of this run has: the tests run side by
/// side, on one group and with the same two identities, so two on the same
/// ports follow each other's clocks.
fn own_base(base: u16) {
    static TAKEN: Mutex<Vec<(u16, std::thread::ThreadId)>> = Mutex::new(Vec::new());
    let own = std::thread::current().id();
    let mut taken = TAKEN.lock().unwrap_or_else(|e| e.into_inner());
    let other = taken
        .iter()
        .find(|(at, thread)| at.abs_diff(base) < 2 && *thread != own)
        .copied();
    if other.is_none() {
        taken.push((base, own));
    }
    // Not under the lock, which the other tests need.
    drop(taken);
    assert!(other.is_none(), "ports from {base}: another test has them");
}

fn setup(base: u16) -> (Ipv4Addr, TestNetwork) {
    let interface: Ipv4Addr = env_alias::var("ANYWAY_STREAM_PTP_TEST_INTERFACE")
        .map(|text| {
            text.parse()
                .expect("ANYWAY_STREAM_PTP_TEST_INTERFACE is an address")
        })
        .unwrap_or(Ipv4Addr::LOCALHOST);
    let allowed = env_alias::var("ANYWAY_STREAM_PTP_TEST_ALLOW_NETWORK").is_ok_and(|v| v == "1");
    assert!(
        interface.is_loopback() || allowed,
        "refusing to serve PTP on {interface}, which is not loopback; \
         set ANYWAY_STREAM_PTP_TEST_ALLOW_NETWORK=1 to allow it"
    );
    own_base(base);
    let ptp_ports = env_alias::var("ANYWAY_STREAM_PTP_TEST_PTP_PORTS").is_ok_and(|v| v == "1");
    let (group, event_port, general_port) = if ptp_ports {
        (Ipv4Addr::new(224, 0, 1, 129), 319, 320)
    } else {
        (Ipv4Addr::new(239, 255, 80, 1), base, base + 1)
    };
    // Loopback is not a wired link (`net::link_kind` reads it `Unknown`),
    // so a clock of last resort would refuse it: these tests say it is.
    let link = interface.is_loopback().then_some(LinkKind::Wired);
    (
        interface,
        TestNetwork {
            group,
            event_port,
            general_port,
            link,
        },
    )
}

/// The system's monotonic clock, the same in every process.
fn mono_ns() -> i64 {
    #[cfg(target_os = "linux")]
    {
        let mut time = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: writes one timespec; this clock always exists on Linux.
        unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC_RAW, &mut time) };
        time.tv_sec * SECOND + time.tv_nsec
    }
    #[cfg(not(target_os = "linux"))]
    {
        // The uptime clock, already system-wide.
        local_now_ns()
    }
}

/// How far this process's local clock is behind the monotonic clock.
fn local_to_mono() -> i64 {
    let before = mono_ns();
    let local = local_now_ns();
    let after = mono_ns();
    (before + after) / 2 - local
}

/// `model`, which maps this process's local clock, mapping the monotonic
/// clock instead.
fn on_mono(model: ClockModel, delta: i64) -> ClockModel {
    ClockModel {
        local_ref: model.local_ref + delta,
        ..model
    }
}

fn start(base: u16, mut config: PtpConfig, identity: u8) -> PtpService {
    let (interface, network) = setup(base);
    config.identity = Some(ClockIdentity([identity; 8]));
    PtpService::start_for_test(interface, config, network).expect("the test clock starts")
}

/// Not a test of its own: the serving process the others start. Does
/// nothing unless started by them.
#[test]
#[ignore = "run by the other tests in this file as their serving process"]
fn serving_child() {
    let Ok(spec) = std::env::var(CHILD) else {
        return;
    };
    let words: Vec<u64> = spec.split(',').map(|w| w.parse().unwrap()).collect();
    let (identity, base, seconds) = (words[0] as u8, words[1] as u16, words[2] as i64);
    // The domain, if given (0 otherwise, as before it could be).
    let domain = words.get(3).map_or(0, |&d| d as u8);
    // For how many seconds, if any, its Announce says its time is
    // traceable: PTP timescale (always), timeTraceable and
    // frequencyTraceable, accuracy 100 ns (0x21).
    let traceable_s = words.get(4).map_or(0, |&s| s as i64);
    if traceable_s > 0 {
        anyway_stream::ordinary_clock::set_announce_for_tests(Some((0x0030, 0x21)));
    }
    // Under AES67's Annex A defaults if the sixth word is 1.
    let mut config = PtpConfig::serve_if_alone(domain);
    if words.get(5) == Some(&1) {
        config.profile = PtpProfile::Aes67Defaults;
    }
    let delta = local_to_mono();
    let service = start(base, config, identity);
    let until = local_now_ns() + seconds * SECOND;
    let traceable_until = local_now_ns() + traceable_s * SECOND;
    let mut traceable = traceable_s > 0;
    let mut cursor = 0;
    while local_now_ns() < until {
        if traceable && local_now_ns() >= traceable_until {
            anyway_stream::ordinary_clock::set_announce_for_tests(None);
            traceable = false;
            println!("ptp-child-event no longer traceable");
        }
        for timed in service.events(&mut cursor) {
            println!("ptp-child-event {:?}", timed.event);
        }
        let status = service.status();
        match service.clock() {
            Some(model) if status.serving() => {
                let model = on_mono(model, delta);
                println!(
                    "ptp-child-model {} {} {}",
                    model.local_ref, model.ptp_ref, model.drift
                );
            }
            _ => println!("ptp-child-role {:?}", status.role),
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// What a serving child has said.
#[derive(Default)]
struct Heard {
    /// Its served time, on the monotonic clock, and when (monotonic) it
    /// was first heard.
    model: Option<ClockModel>,
    serving_since: Option<i64>,
    events: Vec<String>,
}

struct Server {
    child: Child,
    heard: Arc<Mutex<Heard>>,
}

impl Server {
    fn spawn(identity: u8, base: u16, seconds: u64) -> Server {
        Server::spawn_in(identity, base, seconds, 0)
    }

    /// As [`Server::spawn`], serving in `domain`.
    fn spawn_in(identity: u8, base: u16, seconds: u64, domain: u8) -> Server {
        Server::spawn_traceable(identity, base, seconds, domain, 0)
    }

    /// As [`Server::spawn_in`], its Announce saying its time is traceable
    /// for the first `traceable_s` seconds.
    fn spawn_traceable(
        identity: u8,
        base: u16,
        seconds: u64,
        domain: u8,
        traceable_s: u64,
    ) -> Server {
        Server::spawn_with(identity, base, seconds, domain, traceable_s, false)
    }

    /// As [`Server::spawn_traceable`], under [`PtpProfile::Aes67Defaults`]
    /// if `annex_a`.
    fn spawn_with(
        identity: u8,
        base: u16,
        seconds: u64,
        domain: u8,
        traceable_s: u64,
        annex_a: bool,
    ) -> Server {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "serving_child",
                "--exact",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(
                CHILD,
                format!(
                    "{identity},{base},{seconds},{domain},{traceable_s},{}",
                    u8::from(annex_a)
                ),
            )
            .stdout(Stdio::piped())
            .spawn()
            .expect("the serving child starts");
        let heard = Arc::new(Mutex::new(Heard::default()));
        let stdout = child.stdout.take().unwrap();
        let writer = heard.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                let mut heard = writer.lock().unwrap();
                if let Some(rest) = line.strip_prefix("ptp-child-model ") {
                    let parts: Vec<&str> = rest.split(' ').collect();
                    heard.model = Some(ClockModel {
                        local_ref: parts[0].parse().unwrap(),
                        ptp_ref: parts[1].parse().unwrap(),
                        drift: parts[2].parse().unwrap(),
                    });
                    heard.serving_since.get_or_insert_with(mono_ns);
                } else if let Some(event) = line.strip_prefix("ptp-child-event ") {
                    heard.events.push(event.to_string());
                }
            }
        });
        Server { child, heard }
    }

    fn model(&self) -> Option<ClockModel> {
        self.heard.lock().unwrap().model
    }

    /// Waits for it to serve; gives how long that took from now.
    fn wait_serving(&self, limit_s: i64) -> f64 {
        let started = mono_ns();
        while self.model().is_none() {
            assert!(
                mono_ns() - started < limit_s * SECOND,
                "the child did not serve within {limit_s} s"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        (mono_ns() - started) as f64 / 1e9
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Waits for `service` to give a time; gives how long that took, in s.
fn wait_locked(service: &PtpService, limit_s: i64) -> Option<f64> {
    let started = mono_ns();
    while mono_ns() - started < limit_s * SECOND {
        if service.clock().is_some() {
            return Some((mono_ns() - started) as f64 / 1e9);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    None
}

/// The follower's time less the server's, now, in nanoseconds.
fn offset_now(service: &PtpService, server: &Server, delta: i64) -> Option<i64> {
    let ours = on_mono(service.clock()?, delta);
    let theirs = server.model()?;
    let now = mono_ns();
    Some(ours.ptp_ns(now) - theirs.ptp_ns(now))
}

/// Offsets sampled every 100 ms for `seconds`: (mean, largest magnitude),
/// in microseconds.
fn offsets(service: &PtpService, server: &Server, delta: i64, seconds: u64) -> (f64, f64) {
    let mut all = Vec::new();
    for _ in 0..seconds * 10 {
        if let Some(offset) = offset_now(service, server, delta) {
            all.push(offset as f64 / 1e3);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(!all.is_empty(), "no offsets measured");
    let mean = all.iter().sum::<f64>() / all.len() as f64;
    let largest = all.iter().fold(0.0f64, |m, o| m.max(o.abs()));
    (mean, largest)
}

#[test]
#[ignore = "two processes serving PTP on loopback; set ANYWAY_STREAM_PTP_TESTS=1 and pass --ignored"]
fn a_follower_locks_to_a_served_clock_within_10_s() {
    if !enabled() {
        return;
    }
    let base = 41910;
    let server = Server::spawn(SERVER, base, 60);
    let to_serve = server.wait_serving(15);
    let follower = start(base, PtpConfig::follow(0), FOLLOWER);
    let to_lock = wait_locked(&follower, 10).expect("locked within 10 s");
    let status = follower.status();
    println!(
        "measured: server served {to_serve:.2} s after starting; follower locked \
         {to_lock:.2} s after starting (kernel stamps: {}), to {:?}",
        follower.kernel_timestamps(),
        status.grandmaster()
    );
    assert_eq!(status.role, Role::Follower);
    assert_eq!(status.grandmaster(), Some(ClockIdentity([SERVER; 8])));
}

#[test]
#[ignore = "two processes serving PTP on loopback; set ANYWAY_STREAM_PTP_TESTS=1 and pass --ignored"]
fn follower_offset_is_under_500_us() {
    if !enabled() {
        return;
    }
    let base = 41920;
    let delta = local_to_mono();
    let server = Server::spawn(SERVER, base, 60);
    server.wait_serving(15);
    let follower = start(base, PtpConfig::follow(0), FOLLOWER);
    wait_locked(&follower, 10).expect("locked within 10 s");
    // Let the fit settle past its first few Syncs.
    std::thread::sleep(Duration::from_secs(2));
    let (mean, largest) = offsets(&follower, &server, delta, 10);
    let status = follower.status();
    println!(
        "measured: over 10 s after lock, offset mean {mean:+.1} µs, largest {largest:.1} µs; \
         path delay {:.1} µs, jitter {:.1} µs, drift {:+.2} ppm",
        status.follower.path_delay_ns.unwrap_or(0) as f64 / 1e3,
        status.follower.jitter_ns / 1e3,
        status.follower.drift_ppm
    );
    // What a software departure stamp can be off by: half of how long a
    // send of a Sync-sized message takes, as the service stamps it.
    let (interface, network) = setup(base + 5);
    let socket =
        anyway_stream::net::open_sender(interface, 0, anyway_stream::net::DSCP_CLOCK).unwrap();
    let mut lengths: Vec<i64> = (0..1000)
        .map(|_| {
            let before = local_now_ns();
            let _ = socket.send_to(
                &[0u8; 44],
                SocketAddrV4::new(network.group, network.event_port),
            );
            local_now_ns() - before
        })
        .collect();
    lengths.sort();
    println!(
        "measured: send_to of 44 bytes takes median {:.1} µs, 99th percentile {:.1} µs, \
         largest {:.1} µs (a departure stamp is off by up to half of it)",
        lengths[500] as f64 / 1e3,
        lengths[990] as f64 / 1e3,
        lengths[999] as f64 / 1e3
    );
    assert!(largest < 500.0, "largest offset {largest:.1} µs");
}

#[test]
#[ignore = "two processes serving PTP on loopback; set ANYWAY_STREAM_PTP_TESTS=1 and pass --ignored"]
fn killing_the_server_makes_the_follower_serve_without_a_step() {
    if !enabled() {
        return;
    }
    let base = 41930;
    let delta = local_to_mono();
    let mut server = Server::spawn(SERVER, base, 120);
    server.wait_serving(15);
    // A clock of last resort too, but with a worse identity: it follows.
    let follower = start(base, PtpConfig::serve_if_alone(0), FOLLOWER);
    wait_locked(&follower, 10).expect("locked within 10 s");
    std::thread::sleep(Duration::from_secs(3));
    let mut cursor = 0;
    let before: Vec<PtpEvent> = follower
        .events(&mut cursor)
        .iter()
        .map(|timed| timed.event)
        .collect();
    assert!(
        before
            .iter()
            .all(|event| !matches!(event, PtpEvent::Serving { .. })),
        "{before:?}"
    );
    let offset_before = offset_now(&follower, &server, delta).unwrap();
    let last_served = server.model().unwrap();

    let _ = server.child.kill();
    let _ = server.child.wait();
    let killed = mono_ns();
    let mut after = Vec::new();
    let took = loop {
        after.extend(follower.events(&mut cursor).iter().map(|timed| timed.event));
        if follower.status().serving() {
            break (mono_ns() - killed) as f64 / 1e9;
        }
        assert!(mono_ns() - killed < 20 * SECOND, "no takeover: {after:?}");
        std::thread::sleep(Duration::from_millis(10));
    };
    after.extend(follower.events(&mut cursor).iter().map(|timed| timed.event));
    // Its time now, against the server's carried on as it was.
    let ours = on_mono(follower.clock().unwrap(), delta);
    let now = mono_ns();
    let gap = ours.ptp_ns(now) - last_served.ptp_ns(now);
    println!(
        "measured: took over {took:.2} s after the server was killed; offset {:+.1} µs \
         before, {:+.1} µs after against the server's time carried on; events {after:?}",
        offset_before as f64 / 1e3,
        gap as f64 / 1e3
    );
    assert!(
        after.contains(&PtpEvent::Serving { carried_on: true }),
        "{after:?}"
    );
    assert!(
        !after
            .iter()
            .any(|event| matches!(event, PtpEvent::TimeStepped { .. })),
        "{after:?}"
    );
    assert!(gap.abs() < 500_000, "jumped by {gap} ns");
    assert!(took < 10.0, "took over after {took:.2} s");
}

#[test]
#[ignore = "two processes serving PTP on loopback; set ANYWAY_STREAM_PTP_TESTS=1 and pass --ignored"]
fn a_second_server_at_higher_identity_yields_once() {
    if !enabled() {
        return;
    }
    let base = 41940;
    let delta = local_to_mono();
    // This one, with the worse identity, serves first, alone.
    let first = start(base, PtpConfig::serve_if_alone(0), FOLLOWER);
    let to_serve = wait_locked(&first, 10).expect("served within 10 s");
    assert!(first.status().serving());
    let mut cursor = 0;
    let _ = first.events(&mut cursor);
    // A better clock of last resort joins.
    let second = Server::spawn(SERVER, base, 60);
    let second_to_serve = second.wait_serving(15);
    let joined = mono_ns();
    let mut events = Vec::new();
    while mono_ns() - joined < 20 * SECOND {
        events.extend(first.events(&mut cursor).iter().map(|timed| timed.event));
        std::thread::sleep(Duration::from_millis(50));
    }
    let yielded = events
        .iter()
        .filter(|event| matches!(event, PtpEvent::Following { .. }))
        .count();
    let served_again = events
        .iter()
        .filter(|event| matches!(event, PtpEvent::Serving { .. }))
        .count();
    let (mean, largest) = offsets(&first, &second, delta, 3);
    println!(
        "measured: first served {to_serve:.2} s after starting; the second served \
         {second_to_serve:.2} s after starting beside it; then in 20 s the first \
         followed {yielded} time(s) and served again {served_again} time(s); offset \
         after, mean {mean:+.1} µs, largest {largest:.1} µs; events {events:?}; \
         the second's events {:?}",
        second.heard.lock().unwrap().events
    );
    assert_eq!(yielded, 1, "{events:?}");
    assert_eq!(served_again, 0, "{events:?}");
    assert!(!first.status().serving());
    assert_eq!(
        first.status().grandmaster(),
        Some(ClockIdentity([SERVER; 8]))
    );
}

#[test]
#[ignore = "two processes serving PTP on loopback; set ANYWAY_STREAM_PTP_TESTS=1 and pass --ignored"]
fn a_clock_serving_by_quality_leads_a_clock_of_last_resort_with_a_better_identity() {
    if !enabled() {
        return;
    }
    let base = 42010;
    // The child, a clock of last resort (255/255) with the better
    // identity, serves first, alone.
    let last_resort = Server::spawn(SERVER, base, 60);
    last_resort.wait_serving(15);
    // This one serves by quality (250/128, class 248): priority1 250
    // outranks 255, whatever the identities.
    let by_quality = start(base, PtpConfig::serve_by_quality(0), FOLLOWER);
    let advertised = by_quality.advertised().expect("it may serve here");
    assert_eq!((advertised.priority1, advertised.priority2), (250, 128));
    assert_eq!(
        (
            advertised.quality.clock_class,
            advertised.quality.clock_accuracy,
            advertised.quality.offset_scaled_log_variance
        ),
        (248, 0xfe, 0xffff)
    );
    let joined = mono_ns();
    while !by_quality.status().serving() {
        assert!(
            mono_ns() - joined < 20 * SECOND,
            "did not lead within 20 s: {:?}",
            by_quality.status().role
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    println!(
        "measured: led {:.2} s after starting beside a clock of last resort",
        (mono_ns() - joined) as f64 / 1e9
    );
    // And keeps leading: the child yields rather than taking it back.
    std::thread::sleep(Duration::from_secs(8));
    assert!(by_quality.status().serving());
    assert_eq!(by_quality.status().role, Role::Master);
}

#[test]
#[ignore = "two processes serving PTP on loopback; set ANYWAY_STREAM_PTP_TESTS=1 and pass --ignored"]
fn a_follower_pinned_at_run_time_leads_carrying_the_time_without_restarting() {
    if !enabled() {
        return;
    }
    let base = 42030;
    // The child, a clock of last resort with the better identity, serves;
    // this one, at the same priorities, follows it.
    let server = Server::spawn(SERVER, base, 60);
    server.wait_serving(15);
    let delta = local_to_mono();
    let clock = start(base, PtpConfig::serve_if_alone(0), FOLLOWER);
    wait_locked(&clock, 20).expect("it follows the child");
    // Locked, then done listening (6 s from its start).
    std::thread::sleep(Duration::from_secs(7));
    assert_eq!(clock.status().role, Role::Follower);
    let before = offset_now(&clock, &server, delta).expect("both give a time");
    let mut cursor = 0;
    clock.events(&mut cursor);

    // Pinned as primary, at run time: no restart.
    clock.set_priority1(2).expect("it may serve here");
    assert_eq!(clock.advertised().map(|a| a.priority1), Some(2));
    let pinned = mono_ns();
    while !clock.status().serving() {
        assert!(mono_ns() - pinned < 5 * SECOND, "did not lead within 5 s");
        std::thread::sleep(Duration::from_millis(10));
    }
    println!(
        "measured: led {:.3} s after being pinned",
        (mono_ns() - pinned) as f64 / 1e9
    );
    let events: Vec<PtpEvent> = clock
        .events(&mut cursor)
        .into_iter()
        .map(|t| t.event)
        .collect();
    assert!(
        events.contains(&PtpEvent::Priority1Changed { from: 255, to: 2 }),
        "{events:?}"
    );
    assert!(
        events.contains(&PtpEvent::Serving { carried_on: true }),
        "{events:?}"
    );
    // The child yields to it and follows the same time: no step.
    let started = mono_ns();
    loop {
        let yielded = server
            .heard
            .lock()
            .unwrap()
            .events
            .iter()
            .any(|e| e.starts_with("Locked"));
        if yielded {
            break;
        }
        assert!(
            mono_ns() - started < 20 * SECOND,
            "the child did not follow"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    // And it keeps leading: the child does not take the role back.
    std::thread::sleep(Duration::from_secs(8));
    assert_eq!(clock.status().role, Role::Master);
    println!("measured: {before} ns from the child's time when pinned");
    assert!(before.abs() < 1_000_000, "{before}");
    // Nothing stepped on either side: not this clock as it took over, not
    // the child as it yielded and followed.
    let ours: Vec<PtpEvent> = clock
        .events(&mut cursor)
        .into_iter()
        .map(|t| t.event)
        .chain(events)
        .collect();
    assert!(
        !ours
            .iter()
            .any(|e| matches!(e, PtpEvent::TimeStepped { .. })),
        "{ours:?}"
    );
    let theirs = server.heard.lock().unwrap().events.clone();
    assert!(
        !theirs.iter().any(|e| e.starts_with("TimeStepped")),
        "{theirs:?}"
    );
    // The child, following, now gives the time this clock serves.
    let after = offset_now(&clock, &server, delta).expect("both give a time");
    println!("measured: {after} ns from the child's time after it yielded");
    assert!(after.abs() < 1_000_000, "{after}");
}

/// Waits until `until` holds of the service's snapshot, at most
/// `limit_ms`; gives how long it took in ms, sampling every millisecond.
fn snapshot_until(
    service: &PtpService,
    limit_ms: i64,
    until: impl Fn(&anyway_stream::ptp_service::StatusSnapshot) -> bool,
) -> Option<i64> {
    let started = mono_ns();
    while mono_ns() - started < limit_ms * 1_000_000 {
        if service.try_status_snapshot().is_some_and(|s| until(&s)) {
            return Some((mono_ns() - started) / 1_000_000);
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    None
}

fn events_of(service: &PtpService, cursor: &mut u64) -> Vec<PtpEvent> {
    service.events(cursor).iter().map(|t| t.event).collect()
}

#[test]
#[ignore = "two processes serving PTP on loopback; set ANYWAY_STREAM_PTP_TESTS=1 and pass --ignored"]
fn a_follower_told_it_slept_gives_no_time_then_relocks_one_generation_on() {
    if !enabled() {
        return;
    }
    let base = 41950;
    let delta = local_to_mono();
    let server = Server::spawn(SERVER, base, 60);
    server.wait_serving(15);
    let follower = start(base, PtpConfig::follow(0), FOLLOWER);
    wait_locked(&follower, 10).expect("locked within 10 s");
    std::thread::sleep(Duration::from_secs(2));
    let before = follower.try_status_snapshot().unwrap();
    assert!(before.locked);
    let mut cursor = 0;
    let _ = events_of(&follower, &mut cursor);

    follower.fake_sleep_for_test(2 * SECOND);
    // The timer's next pass (every 2 ms) notices.
    let noticed = snapshot_until(&follower, 500, |s| s.resumes == 1).expect("noticed");
    let asleep = follower.try_status_snapshot().unwrap();
    assert!(!asleep.locked, "{asleep:?}");
    assert_eq!(asleep.generation, before.generation);
    assert_eq!(asleep.grandmaster, Some(ClockIdentity([SERVER; 8])));
    assert_eq!(follower.try_clock(), Some(None));
    let relocked = snapshot_until(&follower, 10_000, |s| s.locked).expect("relocked in 10 s");
    let after = follower.try_status_snapshot().unwrap();
    assert_eq!(after.generation, before.generation + 1);
    std::thread::sleep(Duration::from_secs(1));
    let events = events_of(&follower, &mut cursor);
    let (mean, largest) = offsets(&follower, &server, delta, 2);
    let discarded = follower.status().stale_discarded;
    println!(
        "measured: a faked sleep was noticed in {noticed} ms; relocked {relocked} ms \
         after that; {discarded} messages discarded unread; events {events:?}; offset \
         after, mean {mean:+.1} µs, largest {largest:.1} µs"
    );
    assert!(
        matches!(events[0], PtpEvent::Resumed { slept_ns } if (slept_ns - 2 * SECOND).abs() < 1_000_000),
        "{events:?}"
    );
    let stepped: Vec<i64> = events
        .iter()
        .filter_map(|e| match e {
            PtpEvent::TimeStepped { by_ns } => Some(*by_ns),
            _ => None,
        })
        .collect();
    // Faked, so the time is the same: a step of about nothing, said.
    assert_eq!(stepped.len(), 1, "{events:?}");
    assert!(stepped[0].abs() < 1_000_000, "{events:?}");
    assert!(largest < 500.0, "{largest} µs");
}

#[test]
#[ignore = "a PTP clock serving on loopback; set ANYWAY_STREAM_PTP_TESTS=1 and pass --ignored"]
fn a_serving_clock_told_it_slept_stops_listens_and_serves_on() {
    if !enabled() {
        return;
    }
    let base = 41960;
    let clock = start(base, PtpConfig::serve_if_alone(0), FOLLOWER);
    wait_locked(&clock, 10).expect("served within 10 s");
    let served = clock.clock().unwrap();
    let before = clock.try_status_snapshot().unwrap();
    assert!(before.serving);
    let mut cursor = 0;
    let _ = events_of(&clock, &mut cursor);

    let slept = SECOND / 2;
    clock.fake_sleep_for_test(slept);
    let noticed = snapshot_until(&clock, 500, |s| s.resumes == 1).expect("noticed");
    let asleep = clock.try_status_snapshot().unwrap();
    assert!(!asleep.serving && !asleep.locked, "{asleep:?}");
    assert_eq!(asleep.grandmaster, None);
    let again = snapshot_until(&clock, 10_000, |s| s.serving).expect("serves again in 10 s");
    // The full listening period, 6 s.
    assert!(again >= 5_900, "served again after {again} ms");
    let after = clock.try_status_snapshot().unwrap();
    assert_eq!(after.generation, before.generation + 1);
    let now = local_now_ns();
    let moved = clock.clock().unwrap().ptp_ns(now) - served.ptp_ns(now);
    let events = events_of(&clock, &mut cursor);
    println!(
        "measured: noticed in {noticed} ms; served again {again} ms later, its time \
         moved on by {moved} ns; events {events:?}"
    );
    assert!((moved - slept).abs() < 1_000_000, "{moved}");
    assert!(
        matches!(
            events[..],
            [
                PtpEvent::Resumed { .. },
                PtpEvent::Serving { carried_on: false },
                PtpEvent::TimeStepped { by_ns }
            ] if (by_ns - slept).abs() < 1_000_000
        ),
        "{events:?}"
    );
}

/// A stream sent on two legs (SMPTE ST 2022-7) timed by a follower, whose
/// master then goes, while the first leg (the PTP leg) is failing as if
/// its interface were gone: the stream carries on, on the second leg, from
/// the last clock model, with no resync and its RTP timestamps regular.
/// What the README says of PTP on one leg.
#[test]
#[ignore = "two processes serving PTP on loopback; set ANYWAY_STREAM_PTP_TESTS=1 and pass --ignored"]
fn a_two_leg_send_carries_on_from_the_last_model_when_the_ptp_leg_and_its_master_go() {
    anyway_stream::judged::judged(|| {
        use anyway_stream::send_session::{SecondaryLeg, SendConfig, SendSession, Tone};
        if !enabled() {
            return;
        }
        let base = 41970;
        let mut server = Server::spawn(SERVER, base, 120);
        server.wait_serving(15);
        let follower = Arc::new(start(base, PtpConfig::follow(0), FOLLOWER));
        wait_locked(&follower, 10).expect("locked within 10 s");

        // The second leg on another loopback address where there is one.
        let second = if cfg!(target_os = "linux") {
            Ipv4Addr::new(127, 0, 0, 2)
        } else {
            Ipv4Addr::LOCALHOST
        };
        let (group_a, group_b) = (
            Ipv4Addr::new(239, 69, 253, 40),
            Ipv4Addr::new(239, 69, 253, 41),
        );
        let listener = anyway_stream::net::open_receiver(group_b, 5004, second, true)
            .expect("the second leg can be heard on loopback");
        let heard: Arc<Mutex<Vec<(u16, u32)>>> = Arc::default();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let thread = {
            let (heard, stop) = (heard.clone(), stop.clone());
            std::thread::spawn(move || {
                let mut buf = [0u8; 2048];
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    if let Ok(length) = listener.recv(&mut buf) {
                        if length >= 12 {
                            heard.lock().unwrap().push((
                                u16::from_be_bytes([buf[2], buf[3]]),
                                u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]),
                            ));
                        }
                    }
                }
            })
        };
        let mut config = SendConfig::new("two legs, PTP leg lost", 2);
        config.destination = Some(group_a);
        let mut leg = SecondaryLeg::new(second);
        leg.destination = Some(group_b);
        config.secondary = Some(leg);
        let model = follower.clock().expect("locked");
        let mut session =
            SendSession::open(Ipv4Addr::LOCALHOST, config, Some(follower.clone()), model)
                .expect("a two-leg session opens on the follower's clock");
        let mut tone = Tone::new(1000.0, -20.0, 48_000, 2);
        let send_for = |session: &mut SendSession, tone: &mut Tone, seconds: i64| {
            let until = local_now_ns() + seconds * SECOND;
            let mut resyncs = 0;
            while local_now_ns() < until {
                let sent = session.send_next(tone);
                assert!(!sent.failed, "{sent:?}");
                resyncs += sent.resynced as u32;
            }
            resyncs
        };
        assert!(send_for(&mut session, &mut tone, 1) <= 1);

        // The PTP leg goes: its master killed, and the first leg's sends
        // failing as from a gone interface.
        let _ = server.child.kill();
        let _ = server.child.wait();
        session.fail_next_sends_on_leg_for_tests(0, u32::MAX);
        let sent_before = session.leg_sent(1);
        let resyncs = send_for(&mut session, &mut tone, 10);
        let lost_lock = follower.clock().is_none();
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = thread.join();
        let heard = heard.lock().unwrap();
        println!(
            "measured: 10 s after the PTP leg went, the follower had a time: {}; leg 1 sent {} \
         packets, {resyncs} resyncs; first leg away: {}",
            !lost_lock,
            session.leg_sent(1) - sent_before,
            session.leg_away(0)
        );
        assert!(lost_lock, "the follower lost its master in 10 s");
        assert_eq!(resyncs, 0, "the stream went on from the last model");
        assert!(session.leg_away(0) && !session.leg_away(1));
        assert!(session.leg_sent(1) - sent_before >= 9_500);
        // On the second leg: no gap, and the timestamps 48 frames apart.
        assert!(heard.len() > 10_000, "{} heard", heard.len());
        for pair in heard.windows(2) {
            let ((s0, t0), (s1, t1)) = (pair[0], pair[1]);
            assert_eq!(s1.wrapping_sub(s0), 1, "a gap on the second leg");
            assert_eq!(t1.wrapping_sub(t0), 48, "irregular timestamps");
        }
    });
}

#[test]
#[ignore = "two processes serving PTP on loopback; set ANYWAY_STREAM_PTP_TESTS=1 and pass --ignored"]
fn an_st_2059_2_follower_locks_in_domain_127_and_loses_the_master_after_3_to_4_announce_intervals()
{
    if !enabled() {
        return;
    }
    let base = 41980;
    let delta = local_to_mono();
    // This program's own clock, serving under the AES67 media profile
    // (Announce once a second, log 0) but in domain 127.
    let mut server = Server::spawn_in(SERVER, base, 120, 127);
    let to_serve = server.wait_serving(15);
    let mut config = PtpConfig::follow(PtpProfile::St2059_2.default_domain());
    config.profile = PtpProfile::St2059_2;
    let follower = start(base, config, FOLLOWER);
    assert_eq!(follower.domain(), 127);
    let to_lock = wait_locked(&follower, 10).expect("locked within 10 s");
    let status = follower.status();
    assert_eq!(status.role, Role::Follower);
    assert_eq!(status.grandmaster(), Some(ClockIdentity([SERVER; 8])));
    assert_eq!(
        status.not_serving,
        Some(anyway_stream::ordinary_clock::NotServing::FollowOnly)
    );
    std::thread::sleep(Duration::from_secs(3));
    let mut cursor = 0;
    let before = events_of(&follower, &mut cursor);
    assert!(
        !before
            .iter()
            .any(|e| matches!(e, PtpEvent::MasterLost { .. })),
        "{before:?}"
    );

    let _ = server.child.kill();
    let _ = server.child.wait();
    let killed = mono_ns();
    // When the follower said the master was lost, by the event's own time
    // (stamped by the service's poll, every 2 ms), on the monotonic clock.
    let lost_at = loop {
        let found = follower.events(&mut cursor).into_iter().find_map(|timed| {
            matches!(timed.event, PtpEvent::MasterLost { .. }).then_some(timed.at_local_ns)
        });
        if let Some(at) = found {
            break at + delta;
        }
        assert!(
            mono_ns() - killed < 20 * SECOND,
            "the master was never lost"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    let after_kill = (lost_at - killed) as f64 / 1e9;
    println!(
        "measured: server served {to_serve:.2} s after starting; the ST 2059-2 follower \
         locked {to_lock:.2} s after starting, in domain 127; the master was lost \
         {after_kill:.3} s after the server was killed"
    );
    // The server announced every 1 s (log 0), so its last Announce came at
    // most 1 s before the kill, and the loss is due 3 to 4 s after it
    // (three intervals and a random part of up to one): from 2 to 4 s
    // after the kill. The AES67 follower holds a master at least 6 s (5 s
    // after the kill at the soonest). Bounds widened for a loaded machine:
    // an Announce of the server's sent late brings the loss earlier, a
    // poll of the follower's run late brings it later.
    assert!(
        (1.5..4.9).contains(&after_kill),
        "lost {after_kill:.3} s after the kill; expected 2 to 4 s"
    );
    // Following only: nothing served after, whatever is heard.
    std::thread::sleep(Duration::from_secs(1));
    let after = events_of(&follower, &mut cursor);
    assert!(
        !after.iter().any(|e| matches!(e, PtpEvent::Serving { .. })),
        "{after:?}"
    );
    assert!(!follower.status().serving());
}

/// AES67-2018 A.2.2 under [`PtpProfile::Aes67Defaults`], both ends: the
/// server announces every 2 s (logAnnounceInterval 1); the follower
/// follows it once qualified (IEEE 1588-2019 9.3.2.5: two Announces, so
/// one announce interval) and loses it three intervals and a random part
/// of up to one (announceReceiptTimeout 3, 9.2.6.12) after its last
/// Announce: 6 to 8 s, so 4 to 8 s after the kill.
#[test]
#[ignore = "two processes serving PTP on loopback; set ANYWAY_STREAM_PTP_TESTS=1 and pass --ignored"]
fn under_the_annex_a_defaults_a_follower_locks_and_loses_the_master_after_3_to_4_intervals() {
    if !enabled() {
        return;
    }
    let base = 42050;
    let delta = local_to_mono();
    let mut server = Server::spawn_with(SERVER, base, 120, 0, 0, true);
    let to_serve = server.wait_serving(15);
    let mut config = PtpConfig::follow(0);
    config.profile = PtpProfile::Aes67Defaults;
    let follower = start(base, config, FOLLOWER);
    let to_lock = wait_locked(&follower, 15).expect("locked within 15 s");
    let status = follower.status();
    assert_eq!(status.role, Role::Follower);
    assert_eq!(status.grandmaster(), Some(ClockIdentity([SERVER; 8])));

    let mut cursor = 0;
    let _ = events_of(&follower, &mut cursor);
    let _ = server.child.kill();
    let _ = server.child.wait();
    let killed = mono_ns();
    let lost_at = loop {
        let found = follower.events(&mut cursor).into_iter().find_map(|timed| {
            matches!(timed.event, PtpEvent::MasterLost { .. }).then_some(timed.at_local_ns)
        });
        if let Some(at) = found {
            break at + delta;
        }
        assert!(
            mono_ns() - killed < 30 * SECOND,
            "the master was never lost"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    let after_kill = (lost_at - killed) as f64 / 1e9;
    println!(
        "measured: under the Annex A defaults, server served {to_serve:.2} s after \
         starting; follower locked {to_lock:.2} s after starting; the master was lost \
         {after_kill:.3} s after the server was killed"
    );
    // The last Announce came at most 2 s before the kill; the loss is due
    // 6 to 8 s after it. Widened as above for a loaded machine.
    assert!(
        (3.5..8.9).contains(&after_kill),
        "lost {after_kill:.3} s after the kill; expected 4 to 8 s"
    );
}

/// SMPTE ST 2110-30 clause 7, Tables 2 and 3, PTP-timed: under the ST
/// 2059-2 follower profile in domain 127 (the configuration a claim names),
/// a sender and a receiver in this process both follow this program's own
/// clock served by the child, and at each level's corners (its rate and
/// packet time, at the fewest and most channels of its row) the stream is
/// timed by PTP at the receiver and received bit for bit, and its timestamps
/// are the PTP time. One second each.
///
/// A busy machine wakes the sender late, by tens of milliseconds at times,
/// so what is late says nothing: the timestamps are judged by the packet that
/// was least late of the second's 1000 to 8000 (within 20 ms, none ahead of
/// its time), and the receiver by having the last one sent, whenever it was.
#[test]
#[ignore = "two processes serving PTP on loopback; set ANYWAY_STREAM_PTP_TESTS=1 and pass --ignored"]
fn every_level_is_sent_and_received_exact_when_timed_by_st_2059_2_ptp() {
    anyway_stream::judged::judged(|| {
        use anyway_stream::proto::pcm::Encoding::L24;
        if !enabled() {
            return;
        }
        // (level, encoding, rate, packet time, channel counts)
        let corners = [
            ("A", L24, 48_000, 1000, [1, 8]),
            ("AX", L24, 96_000, 1000, [1, 4]),
            ("B", L24, 48_000, 125, [1, 8]),
            ("BX", L24, 96_000, 125, [1, 8]),
            ("C", L24, 48_000, 125, [9, 64]),
            ("CX", L24, 96_000, 125, [9, 32]),
        ];
        exact_when_timed_by_st_2059_2_ptp(41990, 231, &corners, Twist::None);
    });
}

/// SMPTE ST 2110-31, timed by PTP as the levels of ST 2110-30 above are:
/// AM824 at level A's 48 kHz and 1 ms and at level AX's other rates, with
/// two subframe sequences and with the most of the row.
///
/// Left out on Windows in a build without optimisation, each said there: the
/// corners with 360 subframes a packet or more (60 channels at 48 kHz and
/// 125 µs, 30 at 96 kHz), which such a build takes 188 µs a packet to read
/// (an optimised one 15 µs). CI runs them on Linux, optimised.
#[test]
#[ignore = "two processes serving PTP on loopback; set ANYWAY_STREAM_PTP_TESTS=1 and pass --ignored"]
fn am824_is_sent_and_received_exact_when_timed_by_st_2059_2_ptp() {
    use anyway_stream::proto::pcm::Encoding::Am824;
    if !enabled() {
        return;
    }
    let corners = [
        ("A of ST 2110-31", Am824, 48_000, 1000, [2, 6]),
        ("AX of ST 2110-31", Am824, 44_100, 1000, [2, 6]),
        ("AX of ST 2110-31", Am824, 96_000, 1000, [2, 2]),
        ("A and AX of ST 2110-31", Am824, 48_000, 1000, [4, 4]),
        ("AX of ST 2110-31", Am824, 44_100, 1000, [4, 4]),
        ("B of ST 2110-31", Am824, 48_000, 125, [2, 8]),
        ("BX of ST 2110-31", Am824, 44_100, 125, [2, 8]),
        ("BX of ST 2110-31", Am824, 96_000, 125, [2, 4]),
        ("C of ST 2110-31", Am824, 48_000, 125, [10, 60]),
        ("CX of ST 2110-31", Am824, 44_100, 125, [10, 60]),
        ("CX of ST 2110-31", Am824, 96_000, 125, [6, 30]),
    ];
    exact_when_timed_by_st_2059_2_ptp(42080, 226, &corners, Twist::None);
}

/// ST 2110-10 6.2, timed by PTP: RTCP on the stream's port and the next, as
/// many packets as the media's, disturbs no receiver.
#[test]
#[ignore = "two processes serving PTP on loopback; set ANYWAY_STREAM_PTP_TESTS=1 and pass --ignored"]
fn rtcp_beside_the_media_is_ignored_when_timed_by_ptp() {
    use anyway_stream::proto::pcm::Encoding::L24;
    if !enabled() {
        return;
    }
    let corners = [("A", L24, 48_000, 1000, [2, 8])];
    exact_when_timed_by_st_2059_2_ptp(42100, 225, &corners, Twist::Rtcp);
}

/// AES67-2023 7.2 (PICS 7.2.0-3), timed by PTP: a description that says
/// 1 ms of a stream sent in 125 µs packets, and the other way round.
#[test]
#[ignore = "two processes serving PTP on loopback; set ANYWAY_STREAM_PTP_TESTS=1 and pass --ignored"]
fn a_wrong_packet_time_in_the_description_loses_nothing_when_timed_by_ptp() {
    use anyway_stream::proto::pcm::Encoding::L24;
    if !enabled() {
        return;
    }
    for (n, (sent_us, said_frames)) in [(125, 48), (1000, 6)].into_iter().enumerate() {
        let corners = [("wrong ptime", L24, 48_000, sent_us, [2, 8])];
        let (base, net) = (42110 + 10 * n as u16, 223 + n as u8);
        exact_when_timed_by_st_2059_2_ptp(base, net, &corners, Twist::Says(said_frames));
    }
}

/// What is not as it should be around a stream.
#[derive(Clone, Copy)]
enum Twist {
    None,
    /// RTCP on the stream's port and the next, beside every packet.
    Rtcp,
    /// The description says this many frames a packet.
    Says(u32),
}

/// (level, encoding, rate, packet time in microseconds, channel counts)
type Corner = (
    &'static str,
    anyway_stream::proto::pcm::Encoding,
    u32,
    u32,
    [u16; 2],
);

/// Each of `corners` for a second, sent and received in this process with
/// both ends timed by one clock that follows a served one under the ST 2059-2
/// profile (ports from `base`; groups 239.69.`net`.x): see the tests above.
fn exact_when_timed_by_st_2059_2_ptp(base: u16, net: u8, corners: &[Corner], twist: Twist) {
    use anyway_stream::clock::MediaClock;
    use anyway_stream::proto::pcm::Encoding;
    use anyway_stream::proto::sdp::{RefClock, Sdp};
    use anyway_stream::receive_session::{ReceiveOptions, ReceiveSession, Timing};
    use anyway_stream::send_session::{self, PacketSource, SendConfig, SendSession};
    let server = Server::spawn_in(SERVER, base, 180, 127);
    server.wait_serving(15);
    let mut config = PtpConfig::follow(PtpProfile::St2059_2.default_domain());
    config.profile = PtpProfile::St2059_2;
    let follower = Arc::new(start(base, config, FOLLOWER));
    wait_locked(&follower, 10).expect("locked within 10 s");

    /// Each channel a ramp of its own, so every sample is told apart.
    struct Ramp {
        channels: usize,
        /// PTP time by the clock followed, and media time from it, made here:
        /// the sender's own would agree with itself.
        follower: Arc<PtpService>,
        media: MediaClock,
        /// The frame after the last one given.
        next: i64,
        /// How far behind PTP time the frames were when asked for, the least
        /// and the most.
        behind: (i64, i64),
    }
    impl PacketSource for Ramp {
        fn fill(&mut self, frame: i64, _: &ClockModel, _: &MediaClock, samples: &mut [f32]) -> i64 {
            let now = self.follower.clock().expect("still locked");
            let behind = self.media.frame(now.ptp_ns(local_now_ns())) - frame;
            self.behind = (self.behind.0.min(behind), self.behind.1.max(behind));
            self.next = frame + (samples.len() / self.channels) as i64;
            for (i, frame_samples) in samples.chunks_exact_mut(self.channels).enumerate() {
                for (c, sample) in frame_samples.iter_mut().enumerate() {
                    *sample = ramp(frame + i as i64, c);
                }
            }
            frame
        }
    }
    /// The sample of channel `c` at media frame `n`, exact in L24.
    fn ramp(n: i64, c: usize) -> f32 {
        let value = (n + c as i64 * 100_003).rem_euclid(1 << 22) - (1 << 21);
        value as f32 / 8_388_608.0
    }

    let mut group = 0u8;
    for &(level, encoding, rate, packet_us, counts) in corners {
        for channels in counts {
            let at = format!("level {level}, {rate} Hz, {packet_us} µs, {channels} ch");
            let frames = send_session::frames_for_packet_time(rate, packet_us).unwrap();
            let subframes = frames as usize * usize::from(channels);
            let am824 = matches!(encoding, Encoding::Am824);
            if cfg!(all(windows, debug_assertions)) && am824 && subframes >= 360 {
                eprintln!("LEFT OUT: {at}: a build without optimisation cannot keep up; --release");
                continue;
            }
            let mut send = SendConfig::new(format!("level {level}"), channels);
            send.destination = Some(Ipv4Addr::new(239, 69, net, group));
            group += 1;
            send.domain = 127;
            send.encoding = encoding;
            send.sample_rate = rate;
            send.frames_per_packet = frames;
            let model = follower.clock().expect("locked");
            let mut sender =
                SendSession::open(Ipv4Addr::LOCALHOST, send, Some(follower.clone()), model)
                    .unwrap_or_else(|e| panic!("{at}: {e}"));
            let mut described = Sdp::parse(sender.description())
                .expect("the SDP parses")
                .streams()
                .remove(0);
            if let Twist::Says(frames) = twist {
                described.frames_per_packet = frames;
            }
            assert_eq!(
                described.ref_clock,
                RefClock::Ptp {
                    grandmaster: ClockIdentity([SERVER; 8]),
                    domain: 127
                },
                "{at}"
            );
            let receiver = ReceiveSession::start(
                Ipv4Addr::LOCALHOST,
                &described,
                Some(follower.clone()),
                ReceiveOptions::default(),
            )
            .unwrap_or_else(|e| panic!("{at}: {e}"));
            assert_eq!(receiver.timing(), &Timing::Ptp, "{at}");
            let mut source = Ramp {
                channels: channels as usize,
                follower: follower.clone(),
                media: MediaClock {
                    sample_rate: rate,
                    offset: 0,
                },
                next: 0,
                behind: (i64::MAX, i64::MIN),
            };
            let rtcp = anyway_stream::net::open_sender(Ipv4Addr::LOCALHOST, 0, 0).unwrap();
            // The stream's SSRC, off its first packet: with it wherever one
            // could be read, only the packet type tells RTCP from the media.
            let (group, port) = (described.destination, described.port);
            let ear = anyway_stream::net::open_receiver(group, port, Ipv4Addr::LOCALHOST, false);
            let ear = ear.expect("a second listener");
            ear.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            while sender.send_next(&mut source).resynced {}
            let mut heard = [0u8; 2_048];
            assert!(ear.recv(&mut heard).unwrap() > 12, "{at}");
            let ssrc = &heard[8..12];
            // A sender report and a receiver report, a BYE, and one as long
            // as a packet of two channels.
            let reports = [(200u8, 6u16), (201, 7), (203, 1), (200, 74)].map(|(kind, words)| {
                let mut bytes = vec![0x80, kind];
                bytes.extend(words.to_be_bytes());
                bytes.extend(ssrc.repeat(usize::from(words)));
                bytes
            });
            // Sent on the media's own port, but for those too short to be RTP,
            // which are not counted.
            let mut reported = 0;
            let until = local_now_ns() + SECOND;
            while local_now_ns() < until {
                let sent = sender.send_next(&mut source);
                assert!(!sent.failed, "{at}: {sent:?}");
                if let Twist::Rtcp = twist {
                    let report = &reports[sender.sent() as usize % reports.len()];
                    reported += u64::from(report.len() >= 12);
                    for port in [described.port, described.port + 1] {
                        let to = (described.destination, port);
                        rtcp.send_to(report, to).unwrap();
                    }
                }
            }
            let sent = sender.sent();
            let began = mono_ns();
            while receiver.counts().packets < sent && mono_ns() - began < 5 * SECOND {
                std::thread::sleep(Duration::from_millis(5));
            }
            let counts = receiver.counts();
            // An unoptimised build reads 60 subframes of AES3 in about the
            // 125 µs there are, and loses 1 to 4 % on a busy machine; an
            // optimised one lost none of some 110,000 packets.
            let slow = cfg!(debug_assertions) && matches!(encoding, Encoding::Am824);
            let lost_at_most = if slow { sent / 10 } else { sent / 100 };
            assert!(
                counts.packets + lost_at_most >= sent,
                "{at}: {counts:?}, {sent} sent"
            );
            // RTCP on its port is refused, one by one, and nothing else is.
            assert!(
                (reported * 99 / 100..=reported).contains(&counts.rejected),
                "{at}: {reported} reports, {counts:?}"
            );
            assert_eq!(
                (counts.timestamp_jumps, counts.sequence_restarts),
                (0, 0),
                "{at}: {counts:?}"
            );
            // The timestamps are PTP time, on the clock both follow.
            let (least, most) = source.behind;
            assert!(
                (-i64::from(frames)..i64::from(rate) / 50).contains(&least),
                "{at}: the timestamps are {least} to {most} frames behind PTP time"
            );
            // The newest audio is the last sent.
            let mut reader = receiver.reader();
            let head = reader.head().expect("audio arrived");
            let missing = (source.next as u32).wrapping_sub(head) as i32;
            assert!(
                (0..=(1 + counts.lost as i32) * frames as i32).contains(&missing),
                "{at}: the newest audio is {missing} frames before the last sent, {counts:?}"
            );
            // The last 100 ms bit for bit (a lost packet's frames silent).
            let window = rate as usize / 10;
            let c = channels as usize;
            let mut audio = vec![0f32; window * c];
            let first = head.wrapping_sub(window as u32);
            reader.read(first, &mut audio);
            // Media frame of `first`: the timestamp is the frame mod 2^32.
            let frame0 = source.next - i64::from((source.next as u32).wrapping_sub(first));
            let mut silent = 0u64;
            for (i, samples) in audio.chunks_exact(c).enumerate() {
                let want: Vec<f32> = (0..c).map(|k| ramp(frame0 + i as i64, k)).collect();
                if samples == want.as_slice() {
                    continue;
                }
                assert!(samples.iter().all(|s| *s == 0.0), "{at}: frame {i}");
                silent += 1;
            }
            assert!(
                silent <= counts.lost * u64::from(frames),
                "{at}: {silent} frames silent, {} lost",
                counts.lost
            );
            println!(
                "measured: {at}: {sent} packets sent, {} received, {} lost, asked for {least} to \
                 {most} frames behind PTP time",
                counts.packets, counts.lost
            );
        }
    }
}

/// AES67 7.5 (ST 2110-30 6.2.1), timed by PTP: a receiver holds 20 packet
/// times, or 20 ms if that is less. The packets are made here, stamped with
/// the time of the clock the receiver follows. Blocks of 20 packet times go
/// out last packet first, so the first of a block comes 19 packet times
/// after the last; then 17 held back and sent at once. All are placed at
/// 125 µs and at 1 ms: none lost, none too late, the audio bit for bit.
#[test]
#[ignore = "two processes serving PTP on loopback; set ANYWAY_STREAM_PTP_TESTS=1 and pass --ignored"]
fn packets_20_packet_times_out_of_place_are_all_placed_when_timed_by_ptp() {
    use anyway_stream::proto::pcm::Encoding::L24;
    if !enabled() {
        return;
    }
    let (base, groups) = (42090, 227);
    placed_when_timed_by_ptp(base, groups, &[(L24, &[6], true), (L24, &[48], true)]);
}

/// The same of AM824 (ST 2110-31 5.6), once the stream plays: three blocks
/// of its channel status come in order first.
#[test]
#[ignore = "two processes serving PTP on loopback; set ANYWAY_STREAM_PTP_TESTS=1 and pass --ignored"]
fn am824_packets_out_of_place_are_all_placed_when_timed_by_ptp() {
    use anyway_stream::proto::pcm::Encoding::Am824;
    if !enabled() {
        return;
    }
    placed_when_timed_by_ptp(42130, 222, &[(Am824, &[6], true), (Am824, &[48], true)]);
}

/// AES67-2023 7.2 (PICS 7.2.0-2), timed by PTP: the packet time changes
/// from packet to packet, 125 us to 4 ms, and nothing is lost.
#[test]
#[ignore = "two processes serving PTP on loopback; set ANYWAY_STREAM_PTP_TESTS=1 and pass --ignored"]
fn a_change_of_packet_time_loses_nothing_when_timed_by_ptp() {
    use anyway_stream::proto::pcm::Encoding::L24;
    if !enabled() {
        return;
    }
    let lengths = &[6, 12, 48, 16, 192];
    placed_when_timed_by_ptp(42140, 221, &[(L24, lengths, false)]);
}

/// Each case for some 250 packets at 48 kHz, made here and stamped with the
/// time of the clock the receiver follows: (encoding, the packets' lengths
/// in frames, taken in turn, whether out of place as the tests above say).
/// Ports from `base`; groups 239.69.`net`.x.
fn placed_when_timed_by_ptp(
    base: u16,
    net: u8,
    cases: &[(anyway_stream::proto::pcm::Encoding, &[u32], bool)],
) {
    use anyway_stream::net::open_sender;
    use anyway_stream::proto::{pcm::Encoding, sdp::RefClock, sdp::StreamInfo};
    use anyway_stream::receive_session::{ReceiveOptions, ReceiveSession, Timing};
    use anyway_stream::sender::Packetizer;
    let server = Server::spawn(SERVER, base, 60);
    server.wait_serving(15);
    let follower = Arc::new(start(base, PtpConfig::follow(0), FOLLOWER));
    wait_locked(&follower, 10).expect("locked within 10 s");
    for (n, &(encoding, lengths, disorder)) in cases.iter().enumerate() {
        let at = format!("{encoding:?}, {lengths:?} frames a packet");
        let info = StreamInfo {
            name: "out of place".to_string(),
            origin: Ipv4Addr::LOCALHOST,
            session_id: 1,
            session_version: 1,
            destination: Ipv4Addr::new(239, 69, net, n as u8),
            port: 5004,
            ttl: 0,
            payload_type: 97,
            encoding,
            sample_rate: 48_000,
            channels: 2,
            frames_per_packet: lengths[0],
            ref_clock: RefClock::Ptp {
                grandmaster: ClockIdentity([SERVER; 8]),
                domain: 0,
            },
            media_clock_offset: Some(0),
            source: None,
        };
        let receiver = ReceiveSession::start(
            Ipv4Addr::LOCALHOST,
            &info,
            Some(follower.clone()),
            ReceiveOptions::default(),
        )
        .unwrap_or_else(|e| panic!("{at}: {e}"));
        assert_eq!(receiver.timing(), &Timing::Ptp, "{at}");
        let socket = open_sender(Ipv4Addr::LOCALHOST, 0, 0).expect("a sender socket");
        let frame_now = || {
            let ptp_ns = follower
                .clock()
                .expect("still locked")
                .ptp_ns(local_now_ns());
            (i128::from(ptp_ns) * 48_000 / 1_000_000_000) as i64
        };
        // AM824 is silent until a block of channel status in order.
        let (lead, muted) = match encoding {
            Encoding::Am824 => (3 * 192 / i64::from(lengths[0]), 2 * 192 + lengths[0]),
            _ => (0, 0),
        };
        const BLOCKS: i64 = 10;
        let held = lead + BLOCKS * 20 + 1..lead + BLOCKS * 20 + 18;
        // Packet 0's first frame: the present, on a boundary of every length.
        let first = (frame_now() / 192 + 1) * 192;
        let value = |frame: i64, c: i64| {
            let value = (frame + c * 100_003).rem_euclid(1 << 22) as i32 - (1 << 21);
            value as f32 / 8_388_608.0
        };
        let mut packetizer = Packetizer::new(97, encoding, 2, 0x4145_5367, 0);
        let mut ends = vec![first];
        let packets: Vec<Vec<u8>> = (0..held.end)
            .map(|k| {
                let frames = i64::from(lengths[k as usize % lengths.len()]);
                let start = ends[k as usize];
                let audio: Vec<f32> = (start..start + frames)
                    .flat_map(|frame| [value(frame, 0), value(frame, 1)])
                    .collect();
                let mut packet = Vec::new();
                let _ = packetizer.packet_at(start, start as u32, &audio, &mut packet);
                ends.push(start + frames);
                packet
            })
            .collect();
        let send = |k: i64| {
            socket
                .send_to(&packets[k as usize], (info.destination, info.port))
                .expect("sent");
        };
        // Until packet `k` is due.
        let wait = |k: i64| {
            while frame_now() < ends[k as usize] {
                std::thread::sleep(Duration::from_micros(100));
            }
        };
        if disorder {
            for k in 0..=lead {
                wait(k);
                send(k);
            }
            for block in 0..BLOCKS {
                let last = lead + (block + 1) * 20;
                wait(last);
                for k in (last - 19..=last).rev() {
                    send(k);
                }
            }
            wait(held.end);
            held.clone().for_each(&send);
        } else {
            for k in 0..held.end {
                wait(k);
                send(k);
            }
        }
        let total = held.end as u64;
        let began = mono_ns();
        while receiver.counts().packets < total && mono_ns() - began < 5 * SECOND {
            std::thread::sleep(Duration::from_millis(5));
        }
        let counts = receiver.counts();
        assert_eq!(counts.packets, total, "{at}: {counts:?}");
        assert_eq!(
            (
                counts.lost,
                counts.rejected,
                counts.too_late,
                counts.duplicates
            ),
            (0, 0, 0, 0),
            "{at}: {counts:?}"
        );
        if disorder {
            assert!(counts.reordered >= BLOCKS as u64 * 19, "{at}: {counts:?}");
        }
        let mut audio = vec![0f32; (ends[held.end as usize] - first) as usize * 2];
        receiver.reader().read(first as u32, &mut audio);
        for (i, samples) in audio.as_chunks::<2>().0.iter().enumerate() {
            for (c, sample) in samples.iter().enumerate() {
                let want = value(first + i as i64, c as i64);
                if i >= muted as usize {
                    assert_eq!(*sample, want, "{at}: frame {i} channel {c}");
                }
            }
        }
    }
}

/// SMPTE ST 2110-10 clause 8.2, end to end: a sender following, under the
/// ST 2059-2 profile, a grandmaster whose Announce says its time is
/// traceable (PTP timescale, timeTraceable, accuracy 100 ns) describes the
/// stream on both legs by the grandmaster and domain, then traceable time;
/// when the grandmaster stops saying so, a new version names it only. With
/// `name_grandmaster`, a second session never says traceable.
#[test]
#[ignore = "two processes serving PTP on loopback; set ANYWAY_STREAM_PTP_TESTS=1 and pass --ignored"]
fn a_live_sender_says_traceable_time_while_its_grandmaster_does_on_both_legs() {
    use anyway_stream::send_session::{SecondaryLeg, SendConfig, SendSession, Tone};
    if !enabled() {
        return;
    }
    let base = 42060;
    // Traceable for its first 30 s, longer than the waits before the
    // first check (15 s serving, 10 s lock, 5 s) on a slow runner.
    let server = Server::spawn_traceable(SERVER, base, 90, 127, 30);
    server.wait_serving(15);
    let mut config = PtpConfig::follow(PtpProfile::St2059_2.default_domain());
    config.profile = PtpProfile::St2059_2;
    let follower = Arc::new(start(base, config, FOLLOWER));
    wait_locked(&follower, 10).expect("locked within 10 s");

    let open = |name_grandmaster: bool, last: u8| {
        let mut send = SendConfig::new("refclk test", 2);
        send.destination = Some(Ipv4Addr::new(239, 69, 232, last));
        let mut leg = SecondaryLeg::new(Ipv4Addr::LOCALHOST);
        leg.destination = Some(Ipv4Addr::new(239, 69, 232, last + 100));
        send.secondary = Some(leg);
        send.domain = 127;
        send.name_grandmaster = name_grandmaster;
        let model = follower.clock().expect("locked");
        SendSession::open(Ipv4Addr::LOCALHOST, send, Some(follower.clone()), model)
            .expect("a two-leg session opens on the follower's clock")
    };
    let named = format!(
        "a=ts-refclk:ptp=IEEE1588-2008:{}:127\r\n",
        ClockIdentity([SERVER; 8])
    );
    let traceable = "a=ts-refclk:ptp=IEEE1588-2008:traceable\r\n";
    let both = format!("{named}{traceable}");
    let mut session = open(false, 1);
    let mut named_only = open(true, 2);
    let mut tone = Tone::new(1000.0, -20.0, 48_000, 2);
    // Sends on both sessions until `done` says so of the first, or `limit_s`.
    let mut send_until = |session: &mut SendSession,
                          other: &mut SendSession,
                          limit_s: i64,
                          done: &dyn Fn(&str) -> bool| {
        let until = local_now_ns() + limit_s * SECOND;
        let mut changed = 0;
        while local_now_ns() < until && !done(session.description()) {
            changed += session.send_next(&mut tone).grandmaster_changed as u32;
            other.send_next(&mut tone);
        }
        changed
    };
    // Traceable: said, after the named line, on each leg; at open, or
    // once the follower has read the master's Announce.
    send_until(&mut session, &mut named_only, 5, &|d| {
        d.matches(&both).count() == 2
    });
    let description = session.description().to_string();
    assert_eq!(
        description.matches(&both).count(),
        2,
        "named then traceable on each leg:\n{description}"
    );
    assert_eq!(description.matches("a=ts-refclk:").count(), 4);
    let version = |d: &str| {
        d.lines()
            .find_map(|l| l.strip_prefix("o=- "))
            .and_then(|l| l.split(' ').nth(1))
            .and_then(|v| v.parse::<u64>().ok())
            .expect("an o= line")
    };
    let traceable_version = version(&description);
    assert!(
        !named_only.description().contains(traceable),
        "name_grandmaster: never traceable"
    );
    assert_eq!(named_only.description().matches(&named).count(), 2);

    // The master stops saying so (30 s after it started): a new version,
    // naming it only, on both legs.
    let changed = send_until(&mut session, &mut named_only, 40, &|d| {
        !d.contains(traceable)
    });
    let description = session.description().to_string();
    assert!(
        !description.contains(traceable),
        "no longer traceable within 40 s:\n{description}"
    );
    assert_eq!(description.matches(&named).count(), 2, "{description}");
    assert!(version(&description) > traceable_version);
    assert!(changed >= 1, "said as a change of the description");
    println!(
        "measured: traceable at version {traceable_version}, named only at version {}",
        version(&description)
    );
    drop(server);
}

/// The grandmaster goes and none follows: the stream runs on, and says no
/// more that its time is traceable, as a new version, announced again. The
/// last grandmaster is still named: whose time it was.
#[test]
#[ignore = "two processes serving PTP on loopback; set ANYWAY_STREAM_PTP_TESTS=1 and pass --ignored"]
fn a_live_sender_says_traceable_time_no_more_once_its_grandmaster_is_gone() {
    use anyway_stream::proto::sap;
    use anyway_stream::send_session::{SendConfig, SendSession, Tone};
    if !enabled() {
        return;
    }
    let base = 42150;
    let server = Server::spawn_traceable(SERVER, base, 90, 127, 90);
    server.wait_serving(15);
    let mut config = PtpConfig::follow(PtpProfile::St2059_2.default_domain());
    config.profile = PtpProfile::St2059_2;
    let follower = Arc::new(start(base, config, FOLLOWER));
    wait_locked(&follower, 10).expect("locked within 10 s");
    let model = follower.clock().expect("locked");

    let mut send = SendConfig::new("holdover test", 2);
    let group = Ipv4Addr::new(239, 69, 232, 3);
    send.destination = Some(group);
    // Somewhere for the packets to go: on Windows a send on loopback to a
    // group no socket of the machine has joined fails, and is not counted.
    let _member =
        anyway_stream::net::open_receiver(group, send.port, Ipv4Addr::LOCALHOST, true).unwrap();
    send.domain = 127;
    let mut session =
        SendSession::open(Ipv4Addr::LOCALHOST, send, Some(follower.clone()), model).unwrap();
    let named = format!(
        "a=ts-refclk:ptp=IEEE1588-2008:{}:127\r\n",
        ClockIdentity([SERVER; 8])
    );
    let traceable = "a=ts-refclk:ptp=IEEE1588-2008:traceable\r\n";
    let heard =
        anyway_stream::net::open_receiver(sap::MULTICAST, sap::PORT, Ipv4Addr::LOCALHOST, true)
            .unwrap();
    heard.set_nonblocking(true).unwrap();
    let mut tone = Tone::new(1000.0, -20.0, 48_000, 2);
    let mut send_until =
        |session: &mut SendSession, what: &str, done: &dyn Fn(&SendSession) -> bool| {
            let began = local_now_ns();
            let until = began + 20 * SECOND;
            let mut changed = 0;
            while local_now_ns() < until && !done(session) {
                changed += session.send_next(&mut tone).grandmaster_changed as u32;
            }
            assert!(
                done(session),
                "not {what} within 20 s; {} packets sent; {:?}\n{}",
                session.sent(),
                follower.status(),
                session.description()
            );
            println!(
                "measured: {what} after {:.2} s",
                (local_now_ns() - began) as f64 / 1e9
            );
            changed
        };
    send_until(&mut session, "traceable", &|s| {
        s.description().contains(traceable)
    });
    let version = session.stream().session_version;

    drop(server);
    let gone = |_: &SendSession| follower.status().grandmaster().is_none();
    send_until(&mut session, "without a grandmaster", &gone);
    let sent = session.sent();
    let changed = send_until(&mut session, "500 packets on", &|s| s.sent() >= sent + 500);
    let description = session.description().to_string();
    assert!(!description.contains(traceable), "{description}");
    assert!(description.contains(&named), "{description}");
    assert_eq!(session.stream().session_version, version + 1);
    assert!(changed <= 1, "said once");

    // Announced so: the last heard is the new version.
    let mut last = None;
    let mut packet = [0; 2048];
    while let Ok(len) = heard.recv(&mut packet) {
        let text = sap::SapPacket::parse(&packet[..len])
            .unwrap()
            .payload
            .to_string();
        if text.contains("s=holdover test\r\n") {
            last = Some(text);
        }
    }
    assert_eq!(last.as_deref(), Some(&*description));
}

#[test]
#[ignore = "two processes serving PTP on loopback; set ANYWAY_STREAM_PTP_TESTS=1 and pass --ignored"]
fn a_clock_with_an_allow_list_does_not_follow_an_unlisted_master_until_the_list_is_off() {
    if !enabled() {
        return;
    }
    let base = 42070;
    // The child serves, with the better identity.
    let server = Server::spawn(SERVER, base, 40);
    server.wait_serving(15);
    let mut config = PtpConfig::serve_if_alone(0);
    config.allowed_grandmasters =
        Some(anyway_stream::ordinary_clock::AllowedGrandmasters::new(&[]).unwrap());
    let clock = start(base, config, FOLLOWER);
    // Not followed: this clock serves beside it, saying why.
    let started = mono_ns();
    while !clock.status().serving() {
        assert!(mono_ns() - started < 15 * SECOND, "did not serve");
        std::thread::sleep(Duration::from_millis(50));
    }
    let child = ClockIdentity([SERVER; 8]);
    let status = clock.status();
    assert!(status
        .refused_grandmasters
        .iter()
        .flatten()
        .any(|refused| refused.grandmaster == child));
    let mut cursor = 0;
    let events: Vec<PtpEvent> = clock
        .events(&mut cursor)
        .into_iter()
        .map(|t| t.event)
        .collect();
    assert!(
        events.contains(&PtpEvent::GrandmasterRefused { grandmaster: child }),
        "{events:?}"
    );
    // The list off: the child qualifies and is followed.
    clock.set_allowed_grandmasters(None).unwrap();
    let off = mono_ns();
    while !(clock.status().locked() && clock.status().grandmaster() == Some(child)) {
        assert!(
            mono_ns() - off < 20 * SECOND,
            "did not follow the child once the list was off"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(clock.status().role, Role::Follower);
}
