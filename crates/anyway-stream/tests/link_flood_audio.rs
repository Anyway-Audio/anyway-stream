// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! A flood at a link's port while audio runs. From an address that is not
//! allowed it is dropped by the system before the link sees it, and nothing
//! is heard of it. From an allowed one (a forged source) it may cost audio,
//! and still never makes the far end's sender stop as for a full line.
//! Linux: elsewhere a link has no such filter, and loopback no second
//! address.
#![cfg(target_os = "linux")]

use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyway_stream::link_session::{
    LinkAudioFormat, LinkConfig, LinkRole, LinkSession, Pcm, Situation,
};
use anyway_stream::send_session::Tone;

/// Sends `rate` datagrams a second from `from` to `to` until `stop`.
fn flood(from: &str, to: SocketAddr, rate: u64, stop: &AtomicBool, sent: &AtomicU64) {
    let socket = UdpSocket::bind(from).unwrap();
    // As audio looks, so that it is judged as late as it can be.
    let datagram = [0x80u8; 300];
    let began = Instant::now();
    let mut count = 0u64;
    while !stop.load(Ordering::Relaxed) {
        let due = (began.elapsed().as_micros() as u64) * rate / 1_000_000;
        if count >= due {
            std::thread::sleep(Duration::from_micros(200));
            continue;
        }
        // One that is held up does not catch up for ever.
        count = count.max(due.saturating_sub(rate / 50));
        for _ in count..due {
            sent.fetch_add(
                socket.send_to(&datagram, to).is_ok() as u64,
                Ordering::Relaxed,
            );
        }
        count = due;
    }
}

#[test]
fn a_flood_does_not_stop_the_audio() {
    let any = SocketAddr::from(([127, 0, 0, 1], 0));
    let audio = LinkAudioFormat {
        pcm: Pcm::L24,
        channels: 2,
        sample_rate: 48_000,
        frames: 48,
    };
    let tone = || Some((audio, Box::new(Tone::new(997.0, -20.0, 48_000, 2)) as _));
    let mut config = LinkConfig::new("B", LinkRole::Listen(vec![any.ip()]), any);
    config.measure_ms = 1_000;
    let b = LinkSession::open(config.clone(), tone()).unwrap();
    config.role = LinkRole::Call(b.local_addr());
    let a = LinkSession::open(config, tone()).unwrap();
    std::thread::sleep(Duration::from_secs(3));
    assert!(b.status().delay_ns.is_some());

    let mut failures = Vec::new();
    for (who, from) in [
        ("a stranger", "127.0.0.2:0"),
        ("a forged source", "127.0.0.1:0"),
    ] {
        for rate in [16_000, 50_000, 250_000] {
            let before = b.status();
            let (stop, sent) = (AtomicBool::new(false), AtomicU64::new(0));
            let mut tripped = false;
            let began = Instant::now();
            std::thread::scope(|scope| {
                for _ in 0..4 {
                    scope.spawn(|| flood(from, b.local_addr(), rate / 4, &stop, &sent));
                }
                while began.elapsed() < Duration::from_millis(6_500) {
                    std::thread::sleep(Duration::from_millis(50));
                    let situation = a.status().situation;
                    tripped |= matches!(situation, Some(Situation::LineTooSlow { .. }));
                }
                stop.store(true, Ordering::Relaxed);
            });
            let real = sent.load(Ordering::Relaxed) as f64 / began.elapsed().as_secs_f64();
            let after = b.status();
            let dropouts = after.dropouts - before.dropouts;
            println!(
                "{who}, {rate} asked for, {real:.0} datagrams a second: {dropouts} dropouts, \
                 {} packets lost, {} repaired, sender stopped: {tripped}",
                after.lost - before.lost,
                after.repaired - before.repaired,
            );
            // One is left to a machine that is busy with other tests.
            if tripped || (who == "a stranger" && dropouts > 1) {
                failures.push((who, rate, dropouts, tripped));
            }
        }
    }
    assert!(failures.is_empty(), "{failures:?}");
}
