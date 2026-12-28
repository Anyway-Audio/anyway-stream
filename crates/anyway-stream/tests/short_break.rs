// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! A cable out for a moment, on a switch that filters multicast, forgets
//! what a port wanted when its link goes, and does not ask: how soon the
//! stream comes in again.
//!
//! Linux only, ignored by default, and each test does nothing unless
//! `ANYWAY_STREAM_SHORT_BREAK=PID_SWITCH,PID_SENDER` names a process in the
//! switch's and in the sender's network namespace. `scripts/short-break.sh`
//! makes them and says what can be set. Never on a real network:
//! documentation addresses only (RFC 5737).

#![cfg(target_os = "linux")]

use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyway_stream::link::Membership;
use anyway_stream::net::{self, local_now_ns};
use anyway_stream::proto::pcm::Encoding;
use anyway_stream::proto::sdp::{RefClock, StreamInfo};
use anyway_stream::receive_session::{ReceiveOptions, ReceiveSession};
use anyway_stream::sender::Packetizer;

const HERE: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 10);
const SENDER: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 1);
const GROUP: Ipv4Addr = Ipv4Addr::new(239, 69, 250, 91);
const PORT: u16 = 5004;
const FRAMES: u32 = 48;
const MS: i64 = 1_000_000;
/// The switch is asked for its ports' groups every 125 s: who has not come
/// back by then does not.
const GIVEN_UP_MS: i64 = 140_000;

/// Runs `make` in the network namespace of process `pid`: the sockets it
/// makes stay there.
fn inside<T: Send>(pid: u32, make: impl FnOnce() -> T + Send) -> T {
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                let there = std::fs::File::open(format!("/proc/{pid}/ns/net")).unwrap();
                // SAFETY: an open namespace file; only this thread moves.
                let done = unsafe { libc::setns(there.as_raw_fd(), libc::CLONE_NEWNET) };
                assert_eq!(done, 0, "{}", std::io::Error::last_os_error());
                make()
            })
            .join()
            .unwrap()
    })
}

/// The receiver's cable, at its other end: the switch's port. A socket
/// there, so that a break of 5 ms is one of 5 ms.
struct Cable(UdpSocket);

impl Cable {
    fn set(&self, up: bool) {
        // SAFETY: a zeroed `ifreq` is valid; its name is shorter than the
        // field and stays terminated.
        unsafe {
            let mut request: libc::ifreq = std::mem::zeroed();
            for (to, from) in request.ifr_name.iter_mut().zip(b"cable") {
                *to = *from as libc::c_char;
            }
            let socket = self.0.as_raw_fd();
            assert_eq!(
                libc::ioctl(socket, libc::SIOCGIFFLAGS as _, &mut request),
                0
            );
            let flag = libc::IFF_UP as libc::c_short;
            if up {
                request.ifr_ifru.ifru_flags |= flag;
            } else {
                request.ifr_ifru.ifru_flags &= !flag;
            }
            let done = libc::ioctl(socket, libc::SIOCSIFFLAGS as _, &request);
            assert_eq!(done, 0, "{}", std::io::Error::last_os_error());
        }
    }
}

struct Lab {
    cable: Cable,
    session: ReceiveSession,
    /// Who else listens beside the session once it has been silent for 1 s,
    /// as Anyway Route does to say who sends.
    beside: Option<(UdpSocket, Membership)>,
    listens_beside: bool,
    stop: Arc<AtomicBool>,
    seed: u64,
}

impl Drop for Lab {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl Lab {
    fn new(listens_beside: bool) -> Option<Lab> {
        let Ok(value) = std::env::var("ANYWAY_STREAM_SHORT_BREAK") else {
            eprintln!("skipped: run scripts/short-break.sh");
            return None;
        };
        let (switch, sender) = value.split_once(',').expect("PID_SWITCH,PID_SENDER");
        let cable = Cable(inside(switch.parse().unwrap(), || {
            UdpSocket::bind("0.0.0.0:0").unwrap()
        }));
        let socket = inside(sender.parse().unwrap(), || {
            let socket = net::open_sender(SENDER, 8, 0).unwrap();
            socket2::SockRef::from(&socket)
                .set_multicast_if_v4(&SENDER)
                .unwrap();
            socket
        });
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        std::thread::spawn(move || {
            let mut packetizer = Packetizer::new(97, Encoding::L24, 2, 7, 1000);
            let (start, mut n, mut out) = (Instant::now(), 0u32, Vec::new());
            while !stopped.load(Ordering::Relaxed) {
                out.clear();
                packetizer.packet(
                    n.wrapping_mul(FRAMES),
                    &[0.25; FRAMES as usize * 2],
                    &mut out,
                );
                let _ = socket.send_to(&out, SocketAddrV4::new(GROUP, PORT));
                n += 1;
                let due = start + Duration::from_millis(n.into());
                std::thread::sleep(due.saturating_duration_since(Instant::now()));
            }
        });
        let stream = StreamInfo {
            name: "programme".to_string(),
            origin: SENDER,
            session_id: 1,
            session_version: 1,
            destination: GROUP,
            port: PORT,
            ttl: 8,
            payload_type: 97,
            encoding: Encoding::L24,
            sample_rate: 48_000,
            channels: 2,
            frames_per_packet: FRAMES,
            ref_clock: RefClock::Local,
            media_clock_offset: Some(0),
            source: None,
        };
        let session =
            ReceiveSession::start(HERE, &stream, None, ReceiveOptions::default()).unwrap();
        let mut lab = Lab {
            cable,
            session,
            beside: None,
            listens_beside,
            stop,
            seed: 0x9E37_79B9_7F4A_7C15 ^ u64::from(std::process::id()),
        };
        assert!(lab.back(local_now_ns()).is_some(), "the stream never came");
        Some(lab)
    }

    /// One pass of a program's own loop, 5 ms long.
    fn pass(&mut self) {
        std::thread::sleep(Duration::from_millis(5));
        if !self.listens_beside {
            return;
        }
        let now = local_now_ns();
        let silent = self
            .session
            .last_packet_ns()
            .is_none_or(|t| now - t >= 1_000 * MS);
        if !silent {
            self.beside = None;
        } else if let Some((socket, membership)) = &mut self.beside {
            membership.poll(socket, now);
            let mut packet = [0; 2048];
            while socket.recv_from(&mut packet).is_ok() {
                membership.heard(now);
            }
        } else {
            let socket = net::open_receiver(GROUP, PORT, HERE, true).unwrap();
            socket.set_nonblocking(true).unwrap();
            let mut membership = Membership::joined(GROUP, HERE);
            membership.heard(i64::MIN);
            self.beside = Some((socket, membership));
        }
    }

    /// Milliseconds from `since` to the packet from which the stream comes
    /// in for half a second on end.
    fn back(&mut self, since: i64) -> Option<f64> {
        let mut first = None;
        let mut last = since;
        while local_now_ns() - since < GIVEN_UP_MS * MS {
            self.pass();
            let heard = self.session.last_packet_ns().filter(|t| *t > since);
            let Some(heard) = heard else { continue };
            if first.is_none() || heard - last > 100 * MS {
                first = Some(heard);
            }
            last = heard;
            if let Some(first) = first.filter(|f| last - f >= 500 * MS) {
                return Some((first - since) as f64 / MS as f64);
            }
        }
        None
    }

    fn wait(&mut self, ms: i64) {
        let until = local_now_ns() + ms * MS;
        while local_now_ns() < until {
            self.pass();
        }
    }

    fn random(&mut self, below: i64) -> i64 {
        self.seed ^= self.seed << 13;
        self.seed ^= self.seed >> 7;
        self.seed ^= self.seed << 17;
        (self.seed % below as u64) as i64
    }

    /// The cable out for `ms`, at a random moment.
    fn pull(&mut self, ms: i64) -> Option<f64> {
        let pause = 1_500 + self.random(1_500);
        self.wait(pause);
        self.cable.set(false);
        let end = local_now_ns() + ms * MS;
        while end - local_now_ns() > 6 * MS {
            self.pass();
        }
        std::thread::sleep(Duration::from_nanos((end - local_now_ns()).max(0) as u64));
        self.cable.set(true);
        self.back(local_now_ns())
    }
}

fn set(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

fn breaks(what: &str, listens_beside: bool) {
    let Some(mut lab) = Lab::new(listens_beside) else {
        return;
    };
    let times: usize = set("SHORT_BREAK_TIMES").map_or(3, |t| t.parse().unwrap());
    let listens: f64 = set("SHORT_BREAK_LISTENS").map_or(0.0, |s| s.parse().unwrap());
    let lengths = set("SHORT_BREAK_MS").unwrap_or("5 50 200 500 999 1500".into());
    let mut worst: f64 = 0.0;
    for length in lengths.split_whitespace() {
        let length: i64 = length.parse().unwrap();
        let mut took: Vec<f64> = (0..times)
            .map(|_| lab.pull(length).unwrap_or(f64::INFINITY))
            .collect();
        println!("raw {what} {length} {took:.0?}");
        took.sort_by(f64::total_cmp);
        let median = (took[(times - 1) / 2] + took[times / 2]) / 2.0;
        println!(
            "{what}: out for {length} ms, {times} times: back after {median:.0} ms (median), {:.0} ms (worst)",
            took[times - 1]
        );
        worst = worst.max(took[times - 1]);
    }
    // At once, or 1 s later where the link was out for less than a second:
    // the bridge may take nothing for that long after it is up. And room for a
    // busy machine. Where the switch listens first: at the next try.
    let most = if listens > 0.0 {
        2_000.0 * listens + 16_000.0
    } else {
        2_000.0
    };
    assert!(worst < most, "{what}: back only after {worst:.0} ms");
}

#[test]
#[ignore = "run by scripts/short-break.sh, in network namespaces"]
fn a_stream_is_back_at_once_after_a_break_of_any_length() {
    breaks("session", false);
}

#[test]
#[ignore = "run by scripts/short-break.sh, in network namespaces"]
fn another_listener_of_the_group_that_starts_meanwhile_holds_nothing_up() {
    breaks("session and a listener", true);
}
