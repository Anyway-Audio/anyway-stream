// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! A sound card's ordinary thread writes when its last block was captured, and real-time threads,
//! one for each send, read it a thousand times a second. A reader must never wait for the writer:
//! a real-time thread that does keeps the processor from it, and with one on every processor all
//! of them stood still for 950 ms, until Linux took them off (2026-12-23).
//!
//! Ignored: it needs the right to real-time priority (`CAP_SYS_NICE`, or root), and it takes all
//! processors if it fails. Run it alone, best in a virtual machine of two processors:
//! `cargo test -p anyway-stream --test record_in_real_time -- --ignored --nocapture`.

#![cfg(target_os = "linux")]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyway_stream::capture;
use anyway_stream::net::{local_now_ns, sleep_until};
use anyway_stream::realtime::promote_current_thread;

#[test]
#[ignore]
fn sends_never_wait_for_the_cards_thread() {
    const SENDS: usize = 6;
    let (mut card, time) = capture::buffer(2, 48_000, 65_536);
    let stop = Arc::new(AtomicBool::new(false));
    let sends: Vec<_> = (0..SENDS)
        .map(|n| {
            let (time, stop) = (time.clone(), stop.clone());
            std::thread::spawn(move || {
                assert!(
                    promote_current_thread(1_000_000, 100_000),
                    "no right to real-time priority: this test needs it"
                );
                let mut due = local_now_ns() + n as i64 * 7_000;
                let mut longest = 0;
                while !stop.load(Ordering::Relaxed) {
                    due = (due + 1_000_000).max(local_now_ns() - 2_000_000);
                    sleep_until(due);
                    let began = local_now_ns();
                    std::hint::black_box(time.position_at(began));
                    longest = longest.max(local_now_ns() - began);
                }
                longest
            })
        })
        .collect();
    // Far more blocks than a card brings, so that a send soon comes in the middle of one. Before
    // the record had two places, the longest read here was 947 ms (a virtual machine of two
    // processors); at a card's own rate, 946 ms within a minute.
    let block = [0.1f32; 32];
    let began = local_now_ns();
    let mut blocks = 0u64;
    while local_now_ns() - began < 20_000_000_000 {
        card.write(&block, local_now_ns());
        blocks += 1;
        std::thread::sleep(Duration::from_micros(200));
    }
    stop.store(true, Ordering::Relaxed);
    let longest: Vec<i64> = sends.into_iter().map(|s| s.join().unwrap()).collect();
    println!(
        "{blocks} blocks; the longest read of each send, in us: {:?}",
        { longest.iter().map(|ns| ns / 1_000).collect::<Vec<_>>() }
    );
    // Another real-time thread on the same processor may hold one up for its own work.
    assert!(longest.iter().all(|ns| *ns < 50_000_000), "{longest:?} ns");
}
