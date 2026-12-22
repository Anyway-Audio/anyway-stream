// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! A running link asks for no memory: not to send, not to receive, not to
//! ask for lost packets or to send them again. Everything was taken when it
//! was made.

use std::alloc::{GlobalAlloc, Layout, System};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyway_stream::link_session::{LinkAudioFormat, LinkConfig, LinkRole, LinkSession, Pcm};
use anyway_stream::send_session::Tone;

struct Counting;

static ASKED: AtomicU64 = AtomicU64::new(0);

// SAFETY: hands every request to the system's allocator as it came.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ASKED.fetch_add(1, Ordering::Relaxed);
        System.alloc(layout)
    }
    unsafe fn dealloc(&self, at: *mut u8, layout: Layout) {
        System.dealloc(at, layout)
    }
    unsafe fn realloc(&self, at: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        ASKED.fetch_add(1, Ordering::Relaxed);
        System.realloc(at, layout, size)
    }
}

#[global_allocator]
static COUNTING: Counting = Counting;

#[test]
fn a_running_link_asks_for_no_memory() {
    let any = SocketAddr::from(([127, 0, 0, 1], 0));
    let audio = LinkAudioFormat {
        pcm: Pcm::L24,
        channels: 2,
        sample_rate: 48_000,
        frames: 48,
    };
    let tone = || Box::new(Tone::new(997.0, -20.0, 48_000, 2));
    let mut config = LinkConfig::new("B", LinkRole::Listen(vec![any.ip()]), any);
    config.measure_ms = 1_000;
    let b = LinkSession::open(config.clone(), Some((audio, tone()))).unwrap();
    config.role = LinkRole::Call(b.local_addr());
    let a = LinkSession::open(config, Some((audio, tone()))).unwrap();
    std::thread::sleep(Duration::from_secs(4));
    assert!(a.status().delay_ns.is_some() && b.status().delay_ns.is_some());

    // Only the four threads of the two links run now.
    let before = ASKED.load(Ordering::Relaxed);
    std::thread::sleep(Duration::from_secs(3));
    let asked = ASKED.load(Ordering::Relaxed) - before;
    let arrived = a.status().arrived;
    assert!(arrived > 4_000, "{arrived}");
    assert_eq!(asked, 0);
}
