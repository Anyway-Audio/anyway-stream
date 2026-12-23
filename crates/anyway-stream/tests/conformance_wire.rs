// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! `--conformance strict` on the wire: what a strict clock sends, read
//! off loopback by a socket of the test's own, against the same clock in
//! this program's own mode, and the standard election between two
//! clocks (Anyway Base's docs/design/conformance.md, phase 2).
//!
//! Built only with the `test-hooks` feature, ignored by default, and does
//! nothing unless `ANYWAY_STREAM_PTP_TESTS=1`. Loopback only, a group and
//! ports that are not PTP's, domain 110, time to live 0; best run in a
//! network namespace of its own:
//!
//! ```sh
//! cargo test -p anyway-stream --features test-hooks --test conformance_wire --no-run
//! unshare -rn sh -c 'ip link set lo up; ANYWAY_STREAM_PTP_TESTS=1 \
//!   cargo test -p anyway-stream --features test-hooks --test conformance_wire -- --ignored --nocapture'
//! ```

#[path = "../src/env_alias.rs"]
mod env_alias;

use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::time::{Duration, Instant};

use anyway_stream::net::LinkKind;
use anyway_stream::ordinary_clock::Role;
use anyway_stream::proto::ptp::{self, ClockIdentity, Message};
use anyway_stream::ptp_service::{Election, PtpConfig, PtpProfile, PtpService, TestNetwork};
use socket2::{Domain, Protocol, Socket, Type};

/// A domain of its own, never 0.
const DOMAIN: u8 = 110;
const GROUP: Ipv4Addr = Ipv4Addr::new(239, 255, 80, 9);
const EVENT_PORT: u16 = 47_519;
const GENERAL_PORT: u16 = 47_520;
/// timePropertiesDS.currentUtcOffsetValid in the header's flagField
/// (IEEE 1588-2019 Table 37).
const FLAG_UTC_OFFSET_VALID: u16 = 0x0004;

fn enabled() -> bool {
    let on = env_alias::var("ANYWAY_STREAM_PTP_TESTS").is_ok_and(|v| v == "1");
    if !on {
        eprintln!("skipped: set ANYWAY_STREAM_PTP_TESTS=1 to run (in a network namespace)");
    }
    on
}

fn network() -> TestNetwork {
    TestNetwork {
        group: GROUP,
        event_port: EVENT_PORT,
        general_port: GENERAL_PORT,
        link: Some(LinkKind::Wired),
    }
}

fn start(config: PtpConfig) -> PtpService {
    PtpService::start_for_test(Ipv4Addr::LOCALHOST, config, network())
        .expect("a test clock starts on loopback")
}

fn identity(last: u8) -> ClockIdentity {
    ClockIdentity([0x3a, 0xa3, 0xf8, 0, 0, 0, 0x33, last])
}

/// A clock under `--conformance strict`: the AES67 media profile at its
/// Annex A defaults and the standard election, as the command sets it.
fn strict(mut config: PtpConfig, last: u8) -> PtpConfig {
    config.identity = Some(identity(last));
    config.profile = PtpProfile::Aes67Defaults;
    config.election = Election::STANDARD;
    config
}

/// A socket of the test's own on the general port's group, beside the
/// clocks.
fn listener() -> UdpSocket {
    listener_on(GENERAL_PORT)
}

/// The same, on `port`.
fn listener_on(port: u16) -> UdpSocket {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)).unwrap();
    socket.set_reuse_address(true).unwrap();
    #[cfg(unix)]
    socket.set_reuse_port(true).unwrap();
    socket
        .bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, port).into())
        .unwrap();
    socket
        .join_multicast_v4(&GROUP, &Ipv4Addr::LOCALHOST)
        .unwrap();
    socket
        .set_read_timeout(Some(Duration::from_millis(200)))
        .unwrap();
    socket.into()
}

/// The Announces heard from `from` for `seconds`: the header's log
/// interval and flags, and the body.
fn announces(
    socket: &UdpSocket,
    from: ClockIdentity,
    seconds: u64,
) -> Vec<(i8, u16, ptp::Announce)> {
    let mut heard = Vec::new();
    let mut buf = [0u8; 1500];
    let until = Instant::now() + Duration::from_secs(seconds);
    while Instant::now() < until {
        let Ok(n) = socket.recv(&mut buf) else {
            continue;
        };
        if let Ok((header, Message::Announce(announce))) = ptp::parse(&buf[..n]) {
            if header.source.clock == from && header.domain == DOMAIN {
                heard.push((header.log_interval, header.flags, announce));
            }
        }
    }
    heard
}

fn until(limit: Duration, mut done: impl FnMut() -> bool) -> bool {
    let started = Instant::now();
    while started.elapsed() < limit {
        if done() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

/// Strict on the wire: Announces every 2 s (logAnnounceInterval 1,
/// AES67 Annex A), priority1 128, and currentUtcOffsetValid only when
/// this machine knows TAI − UTC; this program's own mode, beside it,
/// announces every second at priority1 250.
#[test]
#[ignore = "a clock serving PTP on loopback; set ANYWAY_STREAM_PTP_TESTS=1 and pass --ignored"]
fn strict_announces_the_annex_a_values() {
    if !enabled() {
        return;
    }
    let socket = listener();
    let tai = anyway_stream::net::tai_offset();
    for (mode, config, log, priority1) in [
        (
            "strict",
            strict(PtpConfig::serve_by_quality(DOMAIN), 0x01),
            1,
            128,
        ),
        (
            "anyway",
            {
                let mut config = PtpConfig::serve_by_quality(DOMAIN);
                config.identity = Some(identity(0x01));
                config
            },
            0,
            250,
        ),
    ] {
        let service = start(config);
        assert!(
            until(Duration::from_secs(30), || service.status().role
                == Role::Master),
            "{mode}: serves within 30 s"
        );
        let heard = announces(&socket, identity(0x01), 9);
        drop(service);
        eprintln!("{mode}: {} Announces", heard.len());
        assert!(!heard.is_empty(), "{mode}: Announces heard");
        for (interval, flags, announce) in &heard {
            assert_eq!(*interval, log, "{mode}: logAnnounceInterval");
            assert_eq!(announce.priority1, priority1, "{mode}: priority1");
            let valid = flags & FLAG_UTC_OFFSET_VALID != 0;
            assert!(!valid || tai.known, "{mode}: valid only when known");
            if valid {
                assert_eq!(announce.utc_offset, tai.seconds, "{mode}");
            }
        }
        // Every 2 s strict, every second in this program's mode: 9 s
        // of listening hears 4 to 5, or 8 to 10.
        let expected = if log == 1 { 3..=6 } else { 7..=11 };
        assert!(expected.contains(&heard.len()), "{mode}: {}", heard.len());
        std::thread::sleep(Duration::from_secs(1));
    }
}

/// IEEE 1588-2019 9.5.10: a Sync's Follow_Up is sent before the next Sync.
/// Read off loopback: by the time a Sync can be read, the Follow_Up of the
/// one before is there to be read too. No clock is compared, so a slow
/// machine changes nothing.
#[test]
#[ignore = "a clock serving PTP on loopback; set ANYWAY_STREAM_PTP_TESTS=1 and pass --ignored"]
fn a_follow_up_is_sent_before_the_next_sync() {
    if !enabled() {
        return;
    }
    let (event, general) = (listener_on(EVENT_PORT), listener());
    general.set_nonblocking(true).unwrap();
    let mut config = PtpConfig::serve_by_quality(DOMAIN);
    config.identity = Some(identity(0x01));
    let service = start(config);
    assert!(
        until(Duration::from_secs(30), || service.status().role
            == Role::Master),
        "serves within 30 s"
    );
    let ours = |buf: &[u8], kind| {
        ptp::parse(buf)
            .ok()
            .map(|(header, _)| header)
            .filter(|h| h.source.clock == identity(0x01) && h.message_type == kind)
            .map(|h| h.sequence_id)
    };
    let mut buf = [0u8; 1500];
    let mut followed = std::collections::HashSet::new();
    let mut last: Option<u16> = None;
    let mut checked = 0;
    let started = Instant::now();
    // 8 Syncs a second: about 10 s.
    while checked < 80 {
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "only {checked} pairs in 30 s"
        );
        let Ok(n) = event.recv(&mut buf) else {
            continue;
        };
        let Some(sync) = ours(&buf[..n], ptp::SYNC) else {
            continue;
        };
        while let Ok(n) = general.recv(&mut buf) {
            followed.extend(ours(&buf[..n], ptp::FOLLOW_UP));
        }
        if let Some(before) = last.replace(sync) {
            assert_eq!(sync, before.wrapping_add(1), "no Sync missed");
            assert!(
                followed.contains(&before),
                "Sync {sync} came before the Follow_Up of {before}"
            );
            checked += 1;
        }
    }
}

/// IEEE 1588-2019 9.5.8 and 9.5.9: Announces and Syncs go at the stated
/// interval: their mean, and nine in ten of them, within 30 %.
#[test]
#[ignore = "a clock serving PTP on loopback; set ANYWAY_STREAM_PTP_TESTS=1 and pass --ignored"]
fn announces_and_syncs_keep_the_stated_interval() {
    if !enabled() {
        return;
    }
    let (event, general) = (listener_on(EVENT_PORT), listener());
    let mut config = PtpConfig::serve_by_quality(DOMAIN);
    config.identity = Some(identity(0x02));
    let service = start(config);
    assert!(
        until(Duration::from_secs(30), || service.status().role
            == Role::Master),
        "serves within 30 s"
    );
    // Each kind on a thread of its own, so that neither waits for the other.
    let arrivals = |socket: UdpSocket, kind: u8, wanted: usize| {
        std::thread::spawn(move || {
            let mut buf = [0u8; 1500];
            let (mut at, mut stated) = (Vec::new(), None);
            let started = Instant::now();
            while at.len() < wanted && started.elapsed() < Duration::from_secs(60) {
                let Ok(n) = socket.recv(&mut buf) else {
                    continue;
                };
                let now = Instant::now();
                if let Ok((header, _)) = ptp::parse(&buf[..n]) {
                    if header.source.clock == identity(0x02) && header.message_type == kind {
                        at.push(now);
                        stated = Some(header.log_interval);
                    }
                }
            }
            (at, stated.expect("one was heard"))
        })
    };
    let announces = arrivals(general, ptp::ANNOUNCE, 31);
    let syncs = arrivals(event, ptp::SYNC, 241);
    for (name, heard) in [("Announce", announces), ("Sync", syncs)] {
        let (at, log) = heard.join().unwrap();
        let interval = 2f64.powi(i32::from(log));
        let gaps: Vec<f64> = at
            .windows(2)
            .map(|w| (w[1] - w[0]).as_secs_f64() / interval)
            .collect();
        assert!(gaps.len() >= 30, "{name}: {} heard", gaps.len());
        let mean = gaps.iter().sum::<f64>() / gaps.len() as f64;
        let near = gaps.iter().filter(|g| (0.7..=1.3).contains(*g)).count();
        println!(
            "measured: {name}: mean {mean:.4} of 2^{log} s, {near} of {}",
            gaps.len()
        );
        assert!((0.7..=1.3).contains(&mean), "{name}: mean {mean}");
        assert!(near * 10 >= gaps.len() * 9, "{name}: {near} within 30 %");
    }
}

/// The standard election between two strict clocks: a better clock that
/// starts while another serves is master as soon as it qualifies (no
/// follow-first, no serve hold), and the other follows it.
#[test]
#[ignore = "two clocks serving PTP on loopback; set ANYWAY_STREAM_PTP_TESTS=1 and pass --ignored"]
fn under_strict_a_better_clock_takes_over_at_once() {
    if !enabled() {
        return;
    }
    let worse = start(strict(PtpConfig::serve_by_quality(DOMAIN), 0x20));
    assert!(
        until(Duration::from_secs(30), || worse.status().role
            == Role::Master),
        "the first serves within 30 s"
    );
    let started = Instant::now();
    let better = start(strict(PtpConfig::prefer(DOMAIN, 100), 0x10));
    assert!(
        until(Duration::from_secs(30), || better.status().role
            == Role::Master
            && worse.status().role == Role::Follower),
        "the better takes over within 30 s: {:?} / {:?}",
        better.status().role,
        worse.status().role
    );
    eprintln!("taken over in {:?}", started.elapsed());
    // No serve hold: once the better is gone the other serves at its
    // receipt time-out (3 Announce intervals of 2 s) and listening,
    // well within 20 s; this program's election waits 48 to 64 s for a
    // better master heard lately to come back.
    drop(better);
    let gone = Instant::now();
    assert!(
        until(Duration::from_secs(20), || worse.status().role
            == Role::Master),
        "serves again within 20 s: {:?}",
        worse.status().role
    );
    eprintln!("serving again {:?} after the better went", gone.elapsed());
    drop(worse);

    let mut held = PtpConfig::serve_by_quality(DOMAIN);
    held.identity = Some(identity(0x21));
    let held = start(held);
    let mut better = PtpConfig::prefer(DOMAIN, 100);
    better.identity = Some(identity(0x11));
    let better = start(better);
    assert!(
        until(Duration::from_secs(60), || held.status().role
            == Role::Follower),
        "this program's election: follows the better within 60 s"
    );
    drop(better);
    std::thread::sleep(Duration::from_secs(20));
    assert_ne!(
        held.status().role,
        Role::Master,
        "this program's election holds off serving for longer than 20 s"
    );
}
