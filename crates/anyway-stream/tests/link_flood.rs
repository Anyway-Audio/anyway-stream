// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! A flood at a link's port from an address it does not allow: the link's
//! thread reads no more than its budget and sleeps between. Linux, which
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

#[test]
fn a_flood_from_a_stranger_does_not_keep_the_link_awake() {
    let bind = SocketAddr::from(([127, 0, 0, 1], 0));
    let config = LinkConfig::new("B", LinkRole::Listen(vec![bind.ip()]), bind);
    let link = LinkSession::open(config, None).unwrap();
    let to = link.local_addr();
    let (stop, sent) = (AtomicBool::new(false), AtomicU64::new(0));
    std::thread::scope(|scope| {
        for _ in 0..2 {
            scope.spawn(|| {
                let stranger = UdpSocket::bind("127.0.0.2:0").unwrap();
                while !stop.load(Ordering::Relaxed) {
                    if stranger.send_to(&[0x80; 200], to).is_ok() {
                        sent.fetch_add(1, Ordering::Relaxed);
                    }
                }
            });
        }
        std::thread::sleep(Duration::from_millis(500));
        let (before, policy) = thread("anyway-link");
        std::thread::sleep(Duration::from_secs(3));
        let (after, _) = thread("anyway-link");
        stop.store(true, Ordering::Relaxed);
        let share = (after - before) / 3.0;
        let flood = sent.load(Ordering::Relaxed);
        assert!(flood > 100_000, "a flood of only {flood}");
        assert!(
            share < 0.4,
            "the link's thread ran {:.0} % of the time",
            share * 100.0
        );
        assert_eq!(policy, 0, "ordinary priority for what anyone may send");
    });
    // At most sixteen a millisecond were looked at.
    let seen = link.status().strangers;
    assert!(seen < 16 * 3_600 + 1_000, "{seen}");
}
