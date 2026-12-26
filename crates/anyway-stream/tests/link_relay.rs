// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! A whole link, sockets and threads and all, over loopback through a relay
//! that loses, delays and reroutes: the same on every system. The listening
//! end sees only the relay's address, so this also shows that a link does
//! not take a packet's source for the far engine.

use std::collections::VecDeque;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyway_stream::link_session::{
    Choice, Health, LinkAudioFormat, LinkConfig, LinkError, LinkRole, LinkSession, LinkStatus, Pcm,
    Situation,
};
use anyway_stream::net::local_now_ns;
use anyway_stream::send_session::{PacketSource, Tone};

fn loopback(port: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], port))
}

/// What the relay does, changed while it runs.
#[derive(Default)]
struct Line {
    /// Packets in a thousand lost, each way.
    lost: AtomicU32,
    /// Audio packets a second let through; 0 for all.
    audio_a_second: AtomicU32,
    /// Everything is lost.
    cut: AtomicBool,
    /// Sends to the listener from another port.
    reroute: AtomicBool,
    stop: AtomicBool,
}

struct Relay {
    line: Arc<Line>,
    port: u16,
    thread: Option<JoinHandle<()>>,
}

impl Relay {
    fn start(listener: SocketAddr, delay: Duration) -> Relay {
        let front = UdpSocket::bind(loopback(0)).unwrap();
        let backs = [(); 2].map(|_| UdpSocket::bind(loopback(0)).unwrap());
        for socket in [&front, &backs[0], &backs[1]] {
            socket.set_nonblocking(true).unwrap();
        }
        let port = front.local_addr().unwrap().port();
        let line = Arc::new(Line::default());
        let shared = line.clone();
        let thread = std::thread::spawn(move || {
            let line = shared;
            let mut caller = None;
            let mut air: VecDeque<(Instant, bool, Vec<u8>)> = VecDeque::new();
            let mut seed = 11u64;
            let mut second = (Instant::now(), 0);
            let mut buffer = [0u8; 2000];
            while !line.stop.load(Ordering::Relaxed) {
                for way in 0..3 {
                    let socket = if way == 0 { &front } else { &backs[way - 1] };
                    while let Ok((length, from)) = socket.recv_from(&mut buffer) {
                        if way == 0 {
                            caller = Some(from);
                        }
                        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                        let lost = (seed >> 33) as u32 % 1000 < line.lost.load(Ordering::Relaxed);
                        let most = line.audio_a_second.load(Ordering::Relaxed);
                        let audio = length > 250;
                        if second.0.elapsed() >= Duration::from_secs(1) {
                            second = (Instant::now(), 0);
                        }
                        second.1 += audio as u32;
                        let over = audio && most > 0 && second.1 > most;
                        if lost || over || line.cut.load(Ordering::Relaxed) {
                            continue;
                        }
                        air.push_back((Instant::now() + delay, way == 0, buffer[..length].into()));
                    }
                }
                while air.front().is_some_and(|(due, ..)| *due <= Instant::now()) {
                    let (_, to_listener, bytes) = air.pop_front().unwrap();
                    if to_listener {
                        let back = &backs[line.reroute.load(Ordering::Relaxed) as usize];
                        let _ = back.send_to(&bytes, listener);
                    } else if let Some(caller) = caller {
                        let _ = front.send_to(&bytes, caller);
                    }
                }
                std::thread::sleep(Duration::from_micros(300));
            }
        });
        Relay {
            line,
            port,
            thread: Some(thread),
        }
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.line.stop.store(true, Ordering::Relaxed);
        let _ = self.thread.take().unwrap().join();
    }
}

const STEREO: LinkAudioFormat = LinkAudioFormat {
    pcm: Pcm::L24,
    channels: 2,
    sample_rate: 48_000,
    frames: 48,
};

fn tone() -> Option<(LinkAudioFormat, Box<dyn PacketSource + Send>)> {
    Some((STEREO, Box::new(Tone::new(997.0, -20.0, 48_000, 2))))
}

fn config(name: &str, role: LinkRole) -> LinkConfig {
    let mut config = LinkConfig::new(name, role, loopback(0));
    config.measure_ms = 2_000;
    config
}

fn listener() -> LinkSession {
    let from: Vec<IpAddr> = vec![loopback(0).ip()];
    LinkSession::open(config("Studio B", LinkRole::Listen(from)), tone()).unwrap()
}

fn caller(port: u16) -> LinkSession {
    LinkSession::open(config("Cabin", LinkRole::Call(loopback(port))), tone()).unwrap()
}

/// Waits until `done`, at most this long; the status then.
fn wait(link: &LinkSession, seconds: u64, done: impl Fn(&LinkStatus) -> bool) -> LinkStatus {
    let began = Instant::now();
    loop {
        let status = link.status();
        if done(&status) {
            return status;
        }
        assert!(
            began.elapsed() < Duration::from_secs(seconds),
            "not within {seconds} s: {status:?}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn is_playing(status: &LinkStatus) -> bool {
    status.situation == Some(Situation::Up) && status.delay_ns.is_some()
}

#[test]
fn audio_goes_both_ways_and_losses_are_repaired_through_a_changing_path() {
    let b = listener();
    let relay = Relay::start(b.local_addr(), Duration::from_millis(10));
    relay.line.lost.store(20, Ordering::Relaxed);
    let a = caller(relay.port);
    for (link, far) in [(&a, "Studio B"), (&b, "Cabin")] {
        let status = wait(link, 10, is_playing);
        assert_eq!(&*status.far_name, far);
    }
    let steady = |when: &str| {
        let before = [&a, &b].map(|link| link.status().dropouts);
        std::thread::sleep(Duration::from_secs(2));
        for (link, before) in [&a, &b].into_iter().zip(before) {
            let status = link.status();
            // A machine under load may make the test's own relay late.
            assert!(status.dropouts - before <= 1, "{when}: {status:?}");
        }
    };
    steady("before the change");

    // The router's mapping changes: another port, the same link.
    let before = [&a, &b].map(LinkSession::status);
    relay.line.reroute.store(true, Ordering::Relaxed);
    wait(&b, 1, |status| status.path != before[1].path);
    // Until all that was lost by it has been played, or not.
    std::thread::sleep(Duration::from_secs(1));
    for (link, before) in [&a, &b].into_iter().zip(before) {
        let status = link.status();
        // A round trip and a half until the new port is used, one for a copy
        // of what was lost by then, and two and a half more where that copy
        // is lost too. A machine that wakes late makes the relay's round trip
        // two to five times longer, and the delay does not grow as much. And a
        // sender that makes 30 packets at a wake may send only 8 copies with
        // them. How many of the change's are heard is then the machine's
        // doing; that copies come again, and that the line is whole after it,
        // is not.
        let covered = 7 * status.round_trip_ns.unwrap() < status.delay_ns.unwrap();
        let lost = status.lost - before.lost;
        let repaired = status.repaired - before.repaired;
        assert!(
            status.dropouts - before.dropouts <= 1 || !covered && repaired > 20,
            "the change, covered {covered}, lost {lost}, repaired {repaired}: {status:?}"
        );
    }
    steady("after the change");

    for link in [&a, &b] {
        let status = link.status();
        assert!(status.repaired > 20, "{status:?}");
        assert_eq!(status.restarts, 0);
        assert_ne!(status.health, Some(Health::Good));
        assert!(status.round_trip_ns.unwrap() >= 20_000_000);
    }

    // And what is played is the tone.
    let audio = a.audio().unwrap();
    let mut reader = audio.reader;
    let now = audio.clock.clock().unwrap().ptp_ns(local_now_ns());
    let mut samples = [0f32; 2 * 960];
    reader.read(
        audio.media.timestamp_at(now).wrapping_sub(960),
        &mut samples,
    );
    let peak = samples.iter().fold(0f32, |peak, s| peak.max(s.abs()));
    assert!((peak - 0.1).abs() < 0.001, "{peak}");
}

/// The check of a new path takes a round trip. On a line longer than the
/// time between two checks (50 ms) each answer came to the check before, and
/// the link never moved: no audio one way until the whole link was called anew.
#[test]
fn a_long_line_that_changes_its_path_is_followed_at_once() {
    let b = listener();
    let relay = Relay::start(b.local_addr(), Duration::from_millis(60));
    let a = caller(relay.port);
    wait(&b, 10, is_playing);
    let before = b.status().path.unwrap();
    relay.line.reroute.store(true, Ordering::Relaxed);
    let status = wait(&b, 1, |status| status.path != Some(before));
    assert_eq!(status.restarts, 0, "the same stream goes on");
    drop(a);
}

#[test]
fn a_line_too_slow_stops_the_sender_and_says_why() {
    let b = listener();
    let relay = Relay::start(b.local_addr(), Duration::from_millis(5));
    let a = caller(relay.port);
    wait(&a, 10, is_playing);
    // Both ways' audio shares it: a quarter of what is needed.
    relay.line.audio_a_second.store(500, Ordering::Relaxed);
    let status = wait(&a, 10, |status| {
        matches!(status.situation, Some(Situation::LineTooSlow { .. }))
    });
    let words = status.situation.unwrap().to_string();
    assert!(
        words.starts_with("Not enough bandwidth. Needs 2.7 Mbit/s"),
        "{words}"
    );
    let sent = a.status().sent;
    std::thread::sleep(Duration::from_secs(1));
    assert!(a.status().sent - sent < 10);
}

#[test]
fn a_cut_line_comes_back_by_itself() {
    let b = listener();
    let relay = Relay::start(b.local_addr(), Duration::from_millis(5));
    let a = caller(relay.port);
    wait(&a, 10, is_playing);
    relay.line.cut.store(true, Ordering::Relaxed);
    wait(&a, 10, |status| {
        matches!(status.situation, Some(Situation::Silent { .. }))
    });
    relay.line.cut.store(false, Ordering::Relaxed);
    let status = wait(&a, 2, is_playing);
    assert_eq!(status.restarts, 0, "the same stream goes on");
    // One, but for a machine that made the relay late too; that it is one is
    // checked in made-up time (`link_session::tests`).
    assert!((1..=3).contains(&status.dropouts), "{status:?}");
}

#[test]
fn an_end_that_leaves_is_known_to_have_left() {
    let b = listener();
    let relay = Relay::start(b.local_addr(), Duration::from_millis(1));
    let a = caller(relay.port);
    let delay = wait(&b, 10, is_playing).delay_ns;
    drop(a);
    wait(&b, 1, |status| status.situation == Some(Situation::Waiting));
    // Another run of the caller is taken at once, and its new stream played
    // at the delay the line is known to need.
    let _a = caller(relay.port);
    let status = wait(&b, 3, |status| status.restarts == 1 && is_playing(status));
    assert_eq!(status.delay_ns, delay);
}

#[test]
fn addresses_outside_private_networks_and_vpns_are_refused() {
    let open = |role: LinkRole, bind: &str| {
        let config = LinkConfig::new("x", role, bind.parse().unwrap());
        LinkSession::open(config, None).map(|_| ())
    };
    let call = |to: &str| LinkRole::Call(to.parse().unwrap());
    let listen = |from: &str| LinkRole::Listen(vec![from.parse().unwrap()]);
    for role in [call("8.8.8.8:5010"), listen("8.8.8.8")] {
        assert!(matches!(
            open(role, "127.0.0.1:0"),
            Err(LinkError::Address(_))
        ));
    }
    assert!(matches!(
        open(call("127.0.0.1:5010"), "8.8.8.8:0"),
        Err(LinkError::Address(_))
    ));
    assert!(matches!(
        open(call("127.0.0.1:5010"), "0.0.0.0:0"),
        Err(LinkError::AnyAddress)
    ));
    assert!(matches!(
        open(LinkRole::Listen(vec![]), "127.0.0.1:0"),
        Err(LinkError::Allowed(0))
    ));
    assert!(matches!(
        open(call("[::1]:5010"), "127.0.0.1:0"),
        Err(LinkError::Families)
    ));
}

#[test]
fn a_networks_broadcast_address_is_no_other_end() {
    // Loopback is a network too: 127.0.0.0/8, where the system says so.
    let call = LinkRole::Call("127.255.255.255:5010".parse().unwrap());
    let opened = LinkSession::open(config("x", call), None);
    if cfg!(target_os = "linux") {
        assert!(matches!(opened, Err(LinkError::Broadcast(_))));
    }
}

#[test]
fn a_link_local_address_is_on_one_network() {
    let open = |bind: &str, role: LinkRole| {
        let config = LinkConfig::new("x", role, bind.parse().unwrap());
        LinkSession::open(config, None).map(|_| ())
    };
    let call = |to: &str| LinkRole::Call(to.parse().unwrap());
    // No zone at this end; then the other end's is another one.
    assert!(matches!(
        open("[fe80::1]:0", call("[fe80::2]:5010")),
        Err(LinkError::Address(_))
    ));
    assert!(matches!(
        open("[fe80::1%7]:0", call("[fe80::2%8]:5010")),
        Err(LinkError::Zone)
    ));
    assert!(matches!(
        open(
            "[::1]:0",
            LinkRole::Listen(vec!["fe80::2".parse().unwrap()])
        ),
        Err(LinkError::Families)
    ));
}

#[test]
fn more_audio_than_this_end_takes_is_refused() {
    let mut listen = config("B", LinkRole::Listen(vec![loopback(0).ip()]));
    listen.takes_channels = 2;
    let b = LinkSession::open(listen, None).unwrap();
    let fast = LinkAudioFormat {
        sample_rate: 96_000,
        frames: 96,
        ..STEREO
    };
    let tone = Tone::new(997.0, -20.0, 96_000, 2);
    let a = LinkSession::open(
        config("A", LinkRole::Call(b.local_addr())),
        Some((fast, Box::new(tone))),
    )
    .unwrap();
    let status = wait(&a, 3, |status| {
        matches!(status.situation, Some(Situation::Refused(_)))
    });
    assert!(status
        .situation
        .unwrap()
        .to_string()
        .contains("a lower rate"));
    assert!(b.audio().is_none());
}

#[test]
fn a_fixed_delay_plays_at_once_and_one_out_of_range_is_refused() {
    let b = listener();
    let mut config = config("Cabin", LinkRole::Call(b.local_addr()));
    config.delay = Choice::Fixed(100_000_000);
    config.ceiling_ms = 500;
    let a = LinkSession::open(config.clone(), None).unwrap();
    let status = wait(&a, 2, is_playing);
    assert_eq!(status.delay_ns, Some(100_000_000));
    config.delay = Choice::Fixed(600_000_000);
    assert!(matches!(
        LinkSession::open(config, None),
        Err(LinkError::Ceiling)
    ));
}

#[cfg(target_os = "linux")]
#[test]
fn a_stranger_hears_nothing() {
    let b = listener();
    // Linux answers for all of 127.0.0.0/8.
    let stranger = UdpSocket::bind("127.0.0.2:0").unwrap();
    stranger
        .set_read_timeout(Some(Duration::from_millis(500)))
        .unwrap();
    use anyway_stream::link_session::core::wire::{Description, Message, MAX_BYTES};
    let mut hello = [0; MAX_BYTES];
    Message::Hello {
        link: 1,
        call: 2,
        cookie: 0,
        from: Description::default(),
    }
    .write(&mut hello);
    for datagram in [
        &hello[..],
        &[0x80, 97, 0, 0],
        &[22, 254, 253],
        b"GET / HTTP",
    ] {
        stranger.send_to(datagram, b.local_addr()).unwrap();
    }
    assert!(stranger.recv(&mut [0; 10]).is_err());
    // All four dropped by the system: the link never saw them.
    let status = wait(&b, 2, |status| status.strangers == 4);
    assert_eq!(status.dropped, 0);
    assert_eq!(status.situation, Some(Situation::Waiting));
}

#[test]
fn ipv6_carries_a_link_too() {
    let v6 = |port| SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], port));
    if UdpSocket::bind(v6(0)).is_err() {
        return; // no IPv6 here
    }
    let mut listen = config("B", LinkRole::Listen(vec![v6(0).ip()]));
    listen.bind = v6(0);
    let b = LinkSession::open(listen, tone()).unwrap();
    let mut call = config("A", LinkRole::Call(b.local_addr()));
    call.bind = v6(0);
    let a = LinkSession::open(call, None).unwrap();
    let status = wait(&a, 10, is_playing);
    assert_eq!(status.dropouts, 0);
}
