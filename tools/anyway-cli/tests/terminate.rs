// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! A supervisor stops `anyway send` with SIGTERM (systemd, launchd) and a
//! terminal's closing sends SIGHUP: both take the way Ctrl-C takes, which
//! withdraws the SAP announcement (a deletion packet), leaves the groups
//! and exits 0. On the loopback interface, so that nothing is sent to a
//! real network.

#![cfg(unix)]

use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use socket2::{Domain, Protocol, Socket, Type};

const SAP_GROUP: Ipv4Addr = Ipv4Addr::new(239, 255, 255, 255);
const SAP_PORT: u16 = 9875;

/// A SAP listener on the loopback interface; none if multicast is not
/// available on it here.
fn listener() -> Option<UdpSocket> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)).ok()?;
    socket.set_reuse_address(true).ok()?;
    #[cfg(any(target_os = "macos", target_os = "freebsd"))]
    socket.set_reuse_port(true).ok()?;
    socket
        .bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, SAP_PORT).into())
        .ok()?;
    socket
        .join_multicast_v4(&SAP_GROUP, &Ipv4Addr::LOCALHOST)
        .ok()?;
    socket
        .set_read_timeout(Some(Duration::from_millis(200)))
        .ok()?;
    Some(socket.into())
}

#[derive(PartialEq, Debug)]
enum Seen {
    Announcement,
    Deletion,
}

/// The next SAP message about `name`, if one arrives in time. Byte 0 of a
/// SAP header is version, address type, reserved, message type (the T bit,
/// 0x04: deletion), encrypted and compressed (RFC 2974, 3).
fn next(socket: &UdpSocket, name: &str, until: Instant) -> Option<Seen> {
    let mut buf = [0u8; 2048];
    while Instant::now() < until {
        let Ok(n) = socket.recv(&mut buf) else {
            continue;
        };
        let packet = &buf[..n];
        if n < 8 || !packet.windows(name.len()).any(|w| w == name.as_bytes()) {
            continue;
        }
        return Some(if packet[0] & 0x04 != 0 {
            Seen::Deletion
        } else {
            Seen::Announcement
        });
    }
    None
}

fn spawn(name: &str, group: &str) -> Child {
    Command::new(env!("CARGO_BIN_EXE_anyway"))
        .args([
            "--interface",
            "127.0.0.1",
            "send",
            "--free-run",
            "--name",
            name,
            "--dest",
            group,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("the anyway binary starts")
}

/// Kills the child if a test fails before it has gone.
struct Reap(Child);

impl Drop for Reap {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn stops_cleanly_on(signal: libc::c_int, name: &str, group: &str) {
    let Some(socket) = listener() else {
        eprintln!("skipped: no multicast on the loopback interface here");
        return;
    };
    let mut child = Reap(spawn(name, group));
    let first = next(&socket, name, Instant::now() + Duration::from_secs(10));
    assert_eq!(
        first,
        Some(Seen::Announcement),
        "announced before the signal"
    );
    // SAFETY: a signal to the child this test started.
    assert_eq!(
        unsafe { libc::kill(child.0.id() as libc::pid_t, signal) },
        0
    );
    // The deletion goes out (the process sends it three times).
    let mut deleted = false;
    let until = Instant::now() + Duration::from_secs(5);
    while let Some(seen) = next(&socket, name, until) {
        if seen == Seen::Deletion {
            deleted = true;
            break;
        }
    }
    assert!(
        deleted,
        "the SAP announcement was withdrawn on signal {signal}"
    );
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.0.try_wait().unwrap() {
            break status;
        }
        if started.elapsed() > Duration::from_secs(5) {
            panic!("still running 5 s after the deletion");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(
        status.code(),
        Some(0),
        "exit code on signal {signal}: {status:?}"
    );
}

#[test]
fn sigterm_withdraws_the_announcement_and_exits_zero() {
    stops_cleanly_on(libc::SIGTERM, "sigterm test tone", "239.69.250.101");
}

#[test]
fn sighup_withdraws_the_announcement_and_exits_zero() {
    stops_cleanly_on(libc::SIGHUP, "sighup test tone", "239.69.250.102");
}

#[test]
fn sigint_withdraws_the_announcement_and_exits_zero() {
    stops_cleanly_on(libc::SIGINT, "sigint test tone", "239.69.250.103");
}
