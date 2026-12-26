// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! What must not stop the sound: an output of the command that nobody
//! reads, and a disk that is full. On loopback, with no sound card.

#![cfg(target_os = "linux")]

use std::io::{Read, Write};
use std::net::{Ipv4Addr, UdpSocket};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// Kills the child when the test ends.
struct Reap(Child);

impl Drop for Reap {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn sender(name: &str, group: &str, more: &[&str], stdout: Stdio) -> Reap {
    let child = Command::new(env!("CARGO_BIN_EXE_anyway"))
        .args(["--interface", "127.0.0.1", "send", "--free-run"])
        .args(["--name", name, "--dest", group])
        .args(more)
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(Stdio::null())
        .spawn()
        .expect("the anyway binary starts");
    Reap(child)
}

/// A member of `group` on loopback, at the streams' port.
fn listening(group: Ipv4Addr) -> UdpSocket {
    let socket = UdpSocket::bind((group, 5004)).unwrap();
    socket
        .join_multicast_v4(&group, &Ipv4Addr::LOCALHOST)
        .unwrap();
    let wait = Some(Duration::from_millis(50));
    socket.set_read_timeout(wait).unwrap();
    socket
}

/// The packets that come to `socket` in `time`.
fn packets(socket: &UdpSocket, time: Duration) -> u32 {
    let mut packet = [0; 2048];
    let until = Instant::now() + time;
    let mut count = 0;
    while Instant::now() < until {
        count += socket.recv(&mut packet).is_ok() as u32;
    }
    count
}

/// A pipe: (the end to read, the end to write).
fn pipe() -> (std::fs::File, OwnedFd) {
    let mut ends = [0; 2];
    // SAFETY: two descriptors are written, and owned from here on.
    let (read, write) = unsafe {
        assert_eq!(libc::pipe2(ends.as_mut_ptr(), libc::O_CLOEXEC), 0);
        (OwnedFd::from_raw_fd(ends[0]), OwnedFd::from_raw_fd(ends[1]))
    };
    (read.into(), write)
}

/// Fills the pipe, so that the next line written to it holds up its writer.
fn fill(write: &OwnedFd) {
    let blocking = |on: bool| {
        let flags = if on { 0 } else { libc::O_NONBLOCK };
        // SAFETY: a flag of a descriptor this holds.
        assert_eq!(
            unsafe { libc::fcntl(write.as_raw_fd(), libc::F_SETFL, flags) },
            0
        );
    };
    let mut to = std::fs::File::from(write.try_clone().unwrap());
    blocking(false);
    while to.write(b"\n").is_ok() {}
    blocking(true);
}

/// `send` whose status lines nobody takes sends on, and gives the newest
/// once they are taken.
#[test]
fn a_status_line_not_read_does_not_stop_the_stream() {
    let group = Ipv4Addr::new(239, 69, 216, 1);
    let socket = listening(group);
    let (mut read, write) = pipe();
    fill(&write);
    let _sender = sender("Held up", &group.to_string(), &[], write.into());
    // Past the first status lines.
    packets(&socket, Duration::from_millis(3_500));
    let sent = packets(&socket, Duration::from_secs(1));
    assert!(sent > 100, "{sent} packets in a second");

    // Read again: the line held up comes, the newest, and then one each
    // second, not one for each second missed.
    let began = Instant::now();
    let (mut text, mut some) = (String::new(), [0; 4096]);
    while text.lines().filter(|l| l.contains("packets sent")).count() < 4 {
        assert!(began.elapsed() < Duration::from_secs(10), "{text}");
        let n = read.read(&mut some).unwrap();
        text.push_str(&String::from_utf8_lossy(&some[..n]));
    }
    assert!(began.elapsed() > Duration::from_millis(800), "{text}");
}

/// Ends at once when it is told to, though an output of it is not read: what
/// it has to say last is given up after a moment. `receive` with its standard
/// output held up, `send` with its standard error.
#[test]
fn a_command_whose_output_is_not_read_ends_when_told_to() {
    let sdp = std::env::temp_dir().join(format!("anyway-held-end-{}.sdp", std::process::id()));
    let path = sdp.to_str().unwrap();
    let _sender = sender(
        "Held end",
        "239.69.216.3",
        &["--sdp-out", path],
        Stdio::null(),
    );
    let began = Instant::now();
    while !std::fs::read_to_string(&sdp).is_ok_and(|text| text.contains("m=audio")) {
        assert!(began.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(20));
    }
    let socket = listening(Ipv4Addr::new(239, 69, 216, 4));
    let send = [
        "send",
        "--free-run",
        "--name",
        "Held",
        "--dest",
        "239.69.216.4",
    ];
    for (what, args, held_err) in [
        ("receive", vec!["receive", "--sdp", path], false),
        ("send", send.to_vec(), true),
    ] {
        let (mut read, write) = pipe();
        let filling = write.try_clone().unwrap();
        let (out, err) = match held_err {
            true => (Stdio::null(), write.into()),
            false => (write.into(), Stdio::null()),
        };
        let mut child = Reap(
            Command::new(env!("CARGO_BIN_EXE_anyway"))
                .args(["--interface", "127.0.0.1"])
                .args(args)
                .stdin(Stdio::null())
                .stdout(out)
                .stderr(err)
                .spawn()
                .unwrap(),
        );
        // Running, past what it says at the start; then the pipe is full.
        if held_err {
            let began = Instant::now();
            while packets(&socket, Duration::from_millis(200)) == 0 {
                assert!(began.elapsed() < Duration::from_secs(20));
            }
        } else {
            let (mut text, mut some) = (String::new(), [0; 4096]);
            while !text.contains(" pkt/s") {
                let n = read.read(&mut some).unwrap();
                assert!(n > 0, "it ended: {text}");
                text.push_str(&String::from_utf8_lossy(&some[..n]));
            }
        }
        fill(&filling);
        std::thread::sleep(Duration::from_millis(2_500));
        // SAFETY: a signal to the child this test started.
        unsafe { libc::kill(child.0.id() as libc::pid_t, libc::SIGINT) };
        let told = Instant::now();
        while child.0.try_wait().unwrap().is_none() {
            let since = told.elapsed();
            assert!(
                since < Duration::from_secs(20),
                "{what} goes on after {since:?}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        drop(read);
    }
    let _ = std::fs::remove_file(&sdp);
}

/// `send` and `receive` whose standard error takes nothing from the start send
/// and receive all the same, and end when they are told to.
#[test]
fn a_standard_error_not_read_from_the_start_holds_nothing_up() {
    let sdp = std::env::temp_dir().join(format!("anyway-held-start-{}.sdp", std::process::id()));
    let path = sdp.to_str().unwrap();
    let group = Ipv4Addr::new(239, 69, 216, 5);
    let socket = UdpSocket::bind((group, 5004)).unwrap();
    socket
        .join_multicast_v4(&group, &Ipv4Addr::LOCALHOST)
        .unwrap();
    socket
        .set_read_timeout(Some(Duration::from_millis(50)))
        .unwrap();
    let held = |args: &[&str], stdout: Stdio| {
        let (read, write) = pipe();
        fill(&write);
        let child = Command::new(env!("CARGO_BIN_EXE_anyway"))
            .args(["--interface", "127.0.0.1"])
            .args(args)
            .stdin(Stdio::null())
            .stdout(stdout)
            .stderr(write)
            .spawn()
            .unwrap();
        (Reap(child), read)
    };
    let group = group.to_string();
    let send = [
        "send",
        "--free-run",
        "--name",
        "Held start",
        "--dest",
        &group,
    ];
    let (mut sender, _not_read) = held(&[&send[..], &["--sdp-out", path]].concat(), Stdio::null());
    packets(&socket, Duration::from_millis(1_500));
    let sent = packets(&socket, Duration::from_secs(1));
    assert!(sent > 500, "{sent} packets in a second");
    // The receiver takes the port.
    drop(socket);

    let (mut out, write) = pipe();
    let (mut receiver, _not_read) = held(&["receive", "--sdp", path], write.into());
    let (text, all) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut some = [0; 4096];
        while let Ok(n @ 1..) = out.read(&mut some) {
            let _ = text.send(String::from_utf8_lossy(&some[..n]).into_owned());
        }
    });
    let began = Instant::now();
    let mut said = String::new();
    while !said.contains(" pkt/s") {
        assert!(began.elapsed() < Duration::from_secs(10), "{said:?}");
        said.extend(all.recv_timeout(Duration::from_millis(100)));
    }
    for (what, child) in [("send", &mut sender), ("receive", &mut receiver)] {
        // SAFETY: a signal to the child this test started.
        unsafe { libc::kill(child.0.id() as libc::pid_t, libc::SIGINT) };
        let told = Instant::now();
        while child.0.try_wait().unwrap().is_none() {
            assert!(told.elapsed() < Duration::from_secs(5), "{what} goes on");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    let _ = std::fs::remove_file(&sdp);
}

/// `receive` whose recording meets a full disk says so once, receives on,
/// and ends with an error.
#[test]
fn a_recording_that_cannot_go_on_does_not_end_the_receive() {
    let sdp = std::env::temp_dir().join(format!("anyway-held-up-{}.sdp", std::process::id()));
    let path = sdp.to_str().unwrap();
    let _sender = sender(
        "Full disk",
        "239.69.216.2",
        &["--sdp-out", path],
        Stdio::null(),
    );
    let began = Instant::now();
    while !std::fs::read_to_string(&sdp).is_ok_and(|text| text.contains("m=audio")) {
        assert!(began.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(20));
    }
    let output = Command::new(env!("CARGO_BIN_EXE_anyway"))
        .args(["--interface", "127.0.0.1", "receive", "--sdp", path])
        .args(["--wav", "/dev/full", "--seconds", "5"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let _ = std::fs::remove_file(&sdp);
    let (out, err) = (
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    assert_eq!(
        err.matches("The stream is still received").count(),
        1,
        "{err}"
    );
    assert!(err.contains("error: the recording stopped after"), "{err}");
    let receiving = out
        .lines()
        .filter(|line| line.contains(" pkt/s") && !line.contains("| 0 pkt/s"))
        .count();
    assert!(receiving >= 2, "{out}\n{err}");
    assert!(err.contains("Done: "), "{err}");
    assert_eq!(output.status.code(), Some(1), "{err}");
}
