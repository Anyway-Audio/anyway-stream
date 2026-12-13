// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! A stream is sent from a real-time thread: once the first packet has
//! gone, `send_next` neither allocates nor frees, whatever it does in the
//! packet: send it, announce the stream again, or look at the clock.
//!
//! The session is on the loopback interface, so that nothing is sent to a
//! real network, and its announcement schedule is run a thousand times as
//! fast: the 1, 2, 4, 8, 16 s of the burst and the 30 s between the
//! announcements after it pass in milliseconds, and about 1.5 s of waiting
//! is more than 70 s of stream time.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::net::Ipv4Addr;

use paradiso::clock::ClockModel;
use paradiso::net;
use paradiso::send_session::{SendConfig, SendSession, Tone};

thread_local! {
    /// Whether this thread is being counted, and its own counts of
    /// allocations and frees: the tests run on threads of their own at
    /// once, and one test's allocations must not land in another's count.
    static COUNTING: Cell<bool> = const { Cell::new(false) };
    static ALLOCATIONS: Cell<usize> = const { Cell::new(0) };
    static FREES: Cell<usize> = const { Cell::new(0) };
}

struct Counting;

/// Adds one to `count` if this thread is being counted. Never allocates:
/// the cells need no initialising, and a thread being torn down is not
/// counted.
fn count(count: &'static std::thread::LocalKey<Cell<usize>>) {
    if COUNTING.try_with(Cell::get).unwrap_or(false) {
        let _ = count.try_with(|c| c.set(c.get() + 1));
    }
}

// SAFETY: every call is passed on to the system allocator unchanged.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count(&ALLOCATIONS);
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        count(&FREES);
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        count(&ALLOCATIONS);
        count(&FREES);
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// Allocations and frees made by `work` on this thread.
fn counted(work: impl FnOnce()) -> (usize, usize) {
    let (allocations, frees) = (ALLOCATIONS.with(Cell::get), FREES.with(Cell::get));
    COUNTING.with(|c| c.set(true));
    work();
    COUNTING.with(|c| c.set(false));
    (
        ALLOCATIONS.with(Cell::get) - allocations,
        FREES.with(Cell::get) - frees,
    )
}

#[test]
fn sending_a_stream_allocates_nothing() {
    // The count sees what it should.
    assert_eq!(
        counted(|| drop(std::hint::black_box(vec![0u8; 64]))),
        (1, 1)
    );

    let mut config = SendConfig::new("no alloc test", 2);
    config.destination = Some(Ipv4Addr::new(239, 69, 250, 77));
    let model = ClockModel::fixed(net::local_now_ns(), net::system_tai_ns());
    let mut session = match SendSession::open(Ipv4Addr::LOCALHOST, config, None, model) {
        Ok(session) => session,
        Err(error) => {
            eprintln!("skipped: no multicast on the loopback interface here: {error}");
            return;
        }
    };
    session.set_time_scale_for_tests(1000);
    let mut tone = Tone::new(1000.0, -20.0, 48_000, 2);

    // Warm-up: the first packet, the first announcement, and the one-time
    // set-up of the sleeps.
    for _ in 0..20 {
        session.send_next(&mut tone);
    }
    let (sent, announced) = (session.sent(), session.announced());
    assert!(announced >= 1, "the stream has been announced");

    // 1,500 packets: 1.5 s of waiting, and 1,500 s of announcement
    // schedule at a thousandfold speed.
    let (allocations, frees) = counted(|| {
        for _ in 0..1_500 {
            let sent = session.send_next(&mut tone);
            assert!(!sent.failed && !sent.resynced);
        }
    });
    let packets = session.sent() - sent;
    let announcements = session.announced() - announced;
    eprintln!(
        "{packets} packets, {announcements} announcements: {allocations} allocations, {frees} frees"
    );
    assert!(packets >= 1_400, "{packets} packets");
    // Many announcements, the burst's among them: 5 in the burst's 31 s
    // and one every 30 s after, so more than two dozen in 1,500 s.
    assert!(announcements >= 25, "{announcements} announcements");
    assert_eq!((allocations, frees), (0, 0));
}
