// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! A flood at a link's port from an address it does not allow: the link's
//! thread never sees it, and sleeps. Linux, which
//! says how long each thread ran.
#![cfg(target_os = "linux")]

use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use anyway_stream::link_session::{LinkConfig, LinkRole, LinkSession};

/// Seconds of processor time the thread of this name has used, and its
/// scheduling policy (0: ordinary).
fn thread(name: &str) -> (f64, u32) {
    for task in std::fs::read_dir("/proc/self/task").unwrap().flatten() {
        let stat = std::fs::read_to_string(task.path().join("stat")).unwrap_or_default();
        let Some((head, tail)) = stat.rsplit_once(") ") else {
            continue;
        };
        if !head.ends_with(&format!("({name}")) {
            continue;
        }
        let fields: Vec<&str> = tail.split(' ').collect();
        // Fields 14, 15 and 41 of proc(5); `tail` begins with field 3.
        let ticks: f64 = fields[11].parse::<f64>().unwrap() + fields[12].parse::<f64>().unwrap();
        return (ticks / 100.0, fields[38].parse().unwrap());
    }
    panic!("no thread {name}");
}

/// The share of the time the link's thread ran while `from` sent as fast as
/// it could.
fn share_under_flood(from: &str, to: SocketAddr) -> f64 {
    let (stop, sent) = (AtomicBool::new(false), AtomicU64::new(0));
    let mut share = 0.0;
    std::thread::scope(|scope| {
        for _ in 0..2 {
            scope.spawn(|| {
                let socket = UdpSocket::bind(from).unwrap();
                while !stop.load(Ordering::Relaxed) {
                    if socket.send_to(&[0x80; 200], to).is_ok() {
                        sent.fetch_add(1, Ordering::Relaxed);
                    }
                }
            });
        }
        std::thread::sleep(Duration::from_millis(500));
        let (before, _) = thread("anyway-link");
        std::thread::sleep(Duration::from_secs(3));
        let (after, _) = thread("anyway-link");
        stop.store(true, Ordering::Relaxed);
        share = (after - before) / 3.0;
    });
    let flood = sent.load(Ordering::Relaxed);
    assert!(flood > 100_000, "a flood of only {flood}");
    println!(
        "{from}: {} datagrams a second, {:.0} % of a core",
        flood * 2 / 7,
        share * 100.0
    );
    share
}

#[test]
fn a_flood_does_not_keep_the_link_awake() {
    let bind = SocketAddr::from(([127, 0, 0, 1], 0));
    let config = LinkConfig::new("B", LinkRole::Listen(vec![bind.ip()]), bind);
    let link = LinkSession::open(config, None).unwrap();
    // A thread gives itself its name, a moment after it is made.
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(
        thread("anyway-link").1,
        0,
        "ordinary priority: it reads what anyone may send"
    );

    // A stranger: the system drops and counts them.
    assert!(share_under_flood("127.0.0.2:0", link.local_addr()) < 0.1);
    std::thread::sleep(Duration::from_millis(300));
    let status = link.status();
    assert!(status.strangers > 100_000, "{status:?}");
    assert!(!status.crowded);

    // From an allowed address the link must look at them: some, and no more.
    assert!(share_under_flood("127.0.0.1:0", link.local_addr()) < 0.8);
    let after = link.status();
    if after.crowded {
        // What was not read is not blamed on strangers.
        assert!(after.unread > 0, "{after:?}");
        let blamed = after.strangers - status.strangers;
        assert!(blamed * 20 < after.unread, "{after:?}");
    }
}
