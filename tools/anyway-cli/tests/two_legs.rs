// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! `anyway send` on two legs and `anyway receive` of both (SMPTE ST
//! 2022-7), the command itself end to end, on the loopback interface only:
//! the sender's two legs are two groups from 127.0.0.1 with a time to live
//! of 0, so nothing reaches a real network. The receiver reads the pair
//! from the sender's description (`--sdp-out`), and `anyway discover`
//! shows the pair as one stream.
//!
//! Loss on one leg is the library's to test (`redundant_receive`,
//! `redundant_end_to_end` in anyway-stream); this checks the command's
//! part: both legs joined, said at the start, in every status line and at
//! the end, and nothing lost.

#![cfg(unix)]

use std::net::{Ipv4Addr, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

/// Kills the child if a test fails before it has gone.
struct Reap(Child);

impl Drop for Reap {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn anyway(args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_anyway"));
    command
        .args(["--interface", "127.0.0.1"])
        .args(args)
        .stdin(Stdio::null());
    command
}

/// Whether multicast works on the loopback interface here; said when not.
fn loopback_multicast() -> bool {
    let group = Ipv4Addr::new(239, 69, 250, 199);
    let probe = || -> std::io::Result<bool> {
        let listener = UdpSocket::bind("0.0.0.0:0")?;
        listener.join_multicast_v4(&group, &Ipv4Addr::LOCALHOST)?;
        listener.set_read_timeout(Some(Duration::from_millis(100)))?;
        let port = listener.local_addr()?.port();
        let sender = UdpSocket::bind("127.0.0.1:0")?;
        sender.set_multicast_ttl_v4(0)?;
        let mut buf = [0u8; 8];
        for _ in 0..10 {
            sender.send_to(b"probe", (group, port))?;
            if listener.recv(&mut buf).is_ok() {
                return Ok(true);
            }
        }
        Ok(false)
    };
    let works = probe().unwrap_or(false);
    if !works {
        eprintln!("skipped: no multicast on the loopback interface here");
    }
    works
}

/// A sender of a tone on two legs, `groups`, for `seconds`, its
/// description written to `sdp`; once that is written.
fn send_two_legs(name: &str, groups: [&str; 2], sdp: &Path, seconds: u32) -> Reap {
    let child = anyway(&[
        "send",
        "--free-run",
        "--name",
        name,
        "--dest",
        groups[0],
        "--secondary-dest",
        groups[1],
        "--seconds",
        &seconds.to_string(),
        "--sdp-out",
        sdp.to_str().unwrap(),
    ])
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .spawn()
    .expect("the anyway binary starts");
    let reap = Reap(child);
    let until = Instant::now() + Duration::from_secs(10);
    while !std::fs::read_to_string(sdp).is_ok_and(|text| text.contains("a=group:DUP")) {
        assert!(Instant::now() < until, "no description written");
        std::thread::sleep(Duration::from_millis(50));
    }
    reap
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("anyway-two-legs-{}-{name}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn text(output: &Output) -> (String, String) {
    (
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

#[test]
fn receive_takes_both_legs_of_a_pair_and_says_each() {
    if !loopback_multicast() {
        return;
    }
    let dir = scratch("receive");
    let sdp = dir.join("pair.sdp");
    let _sender = send_two_legs(
        "two legs receive test",
        ["239.69.250.111", "239.69.250.112"],
        &sdp,
        8,
    );
    let output = anyway(&["receive", "--sdp", sdp.to_str().unwrap(), "--seconds", "3"])
        .output()
        .expect("receive runs");
    std::fs::remove_dir_all(&dir).ok();
    let (out, err) = text(&output);
    assert!(output.status.success(), "{err}");
    assert!(
        err.contains(
            "ST 2022-7: 2 legs, Class A (the legs may differ by up to 10 ms; the network is \
             allowed 20 ms): A 239.69.250.111:5004 from 127.0.0.1 on 127.0.0.1; \
             B 239.69.250.112:5004 from 127.0.0.1 on 127.0.0.1"
        ),
        "{err}"
    );
    let lines: Vec<&str> = out.lines().filter(|l| l.contains(" pkt/s ")).collect();
    assert!(lines.len() >= 2, "{out}");
    // Once both legs are heard: nothing missed on either, protected.
    let last = lines.last().unwrap();
    assert!(last.contains("lost 0 "), "{last}");
    // (Packets one leg brought before the other was first heard count
    // as filled in: not judged.)
    assert!(last.contains("| legs A 0 missed / B 0 missed | "), "{last}");
    assert!(last.contains(" filled in | protected"), "{last}");
    assert!(err.contains("Leg A: "), "{err}");
    assert!(err.contains("Leg B: "), "{err}");
    assert!(!err.contains("not protected"), "{err}");
}

#[test]
fn receive_primary_only_takes_one_leg_and_says_so() {
    if !loopback_multicast() {
        return;
    }
    let dir = scratch("primary");
    let sdp = dir.join("pair.sdp");
    let _sender = send_two_legs(
        "two legs primary test",
        ["239.69.250.113", "239.69.250.114"],
        &sdp,
        6,
    );
    let output = anyway(&[
        "receive",
        "--sdp",
        sdp.to_str().unwrap(),
        "--seconds",
        "2",
        "--primary-only",
    ])
    .output()
    .expect("receive runs");
    std::fs::remove_dir_all(&dir).ok();
    let (out, err) = text(&output);
    assert!(output.status.success(), "{err}");
    assert!(
        err.contains("--primary-only: receiving the first alone"),
        "{err}"
    );
    assert!(!err.contains("ST 2022-7: 2 legs"), "{err}");
    assert!(!out.contains("| legs "), "{out}");
    assert!(out.lines().any(|l| l.contains(" pkt/s ")), "{out}");
}

#[test]
fn discover_shows_a_pair_once() {
    if !loopback_multicast() {
        return;
    }
    let dir = scratch("discover");
    let sdp = dir.join("pair.sdp");
    let name = format!("two legs discover {}", std::process::id());
    let _sender = send_two_legs(&name, ["239.69.250.115", "239.69.250.116"], &sdp, 8);
    let output = anyway(&["discover", "--seconds", "4"])
        .output()
        .expect("discover runs");
    std::fs::remove_dir_all(&dir).ok();
    let (out, _) = text(&output);
    let ours: Vec<&str> = out
        .lines()
        .filter(|l| l.starts_with('+') && l.contains(&name))
        .collect();
    assert_eq!(ours.len(), 1, "{out}");
    assert!(
        ours[0].ends_with("[ST 2022-7, 2 legs; also secondary 239.69.250.116:5004]"),
        "{}",
        ours[0]
    );
}

/// A second leg that cannot be opened (its interface is no address of
/// this machine: a documentation address, never sent to): the stream is
/// received on the first leg alone, saying why, rather than not at all.
#[test]
fn legs_that_cannot_be_received_together_fall_back_to_the_first() {
    if !loopback_multicast() {
        return;
    }
    let dir = scratch("fallback");
    let sdp = dir.join("pair.sdp");
    std::fs::write(
        &sdp,
        "v=0\r\no=- 81 1 IN IP4 127.0.0.1\r\ns=Fallback\r\nt=0 0\r\n\
         a=group:DUP primary secondary\r\n\
         m=audio 5004 RTP/AVP 97\r\nc=IN IP4 239.69.250.117/0\r\n\
         a=rtpmap:97 L24/48000/2\r\na=ptime:1\r\na=mediaclk:direct=0\r\na=mid:primary\r\n\
         m=audio 5004 RTP/AVP 97\r\nc=IN IP4 239.69.250.118/0\r\n\
         a=rtpmap:97 L24/48000/2\r\na=ptime:1\r\na=mediaclk:direct=0\r\na=mid:secondary\r\n",
    )
    .unwrap();
    let output = anyway(&[
        "receive",
        "--sdp",
        sdp.to_str().unwrap(),
        "--seconds",
        "1",
        "--secondary-interface",
        "192.0.2.77",
    ])
    .output()
    .expect("receive runs");
    std::fs::remove_dir_all(&dir).ok();
    let (out, err) = text(&output);
    assert!(output.status.success(), "{err}");
    assert!(
        err.contains("cannot be received together") && err.contains("first leg alone"),
        "{err}"
    );
    assert!(!out.contains("| legs "), "{out}");
}
