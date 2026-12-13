// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The audio callback asks for no memory: once a mixer is built, rendering
//! blocks, including taking in a feed and retiring one, neither allocates
//! nor frees.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::mpsc::sync_channel;
use std::sync::Arc;

use paradiso::clock::{ClockModel, MediaClock};
use paradiso::playout::LinkOffset;
use paradiso::ring::ring;
use paradiso::stream_clock::SharedStreamClock;
use paradiso_audio::{feed_state, FeedConfig, FeedId, Mixer, MixerCommand};

static ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);
static FREES: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    /// Only the thread under test is counted, not the test harness's.
    static COUNTING: Cell<bool> = const { Cell::new(false) };
}

struct Counting;

fn counting() -> bool {
    COUNTING.try_with(Cell::get).unwrap_or(false)
}

// SAFETY: every call is passed on to the system allocator unchanged.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if counting() {
            ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        }
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if counting() {
            FREES.fetch_add(1, Ordering::Relaxed);
        }
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if counting() {
            ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
            FREES.fetch_add(1, Ordering::Relaxed);
        }
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn feed() -> FeedConfig {
    let clock = Arc::new(SharedStreamClock::new());
    clock.publish(Some(ClockModel::fixed(0, 1_797_000_000_000_000_000)));
    let (_writer, reader) = ring(1, 48_000);
    FeedConfig {
        reader,
        clock,
        running_late: Arc::new(AtomicU32::new(0)),
        media: MediaClock {
            sample_rate: 48_000,
            offset: 0,
        },
        link_offset: LinkOffset::fixed(48_000, 2400),
        stream_channels: 1,
        map: vec![Some(0), Some(0)],
    }
}

#[test]
fn render_allocates_nothing() {
    let (commands, command_rx) = sync_channel(128);
    let (retired_tx, retired) = sync_channel(128);
    let mut mixer = Mixer::new(2, 48_000, command_rx, retired_tx);
    let mut data = vec![0.0f32; 480 * 2];

    let (first, second) = (FeedId(0), FeedId(1));
    for id in [first, second] {
        let state = feed_state(feed(), 48_000, 2).unwrap();
        commands.try_send(MixerCommand::Add(id, state)).unwrap();
    }
    // One block takes both feeds in, so that the Remove below is for a
    // feed the mixer already holds.
    mixer.render(&mut data, 5_000_000, 5_000_000);
    commands.try_send(MixerCommand::Remove(first)).unwrap();
    let state = feed_state(feed(), 48_000, 2).unwrap();
    commands
        .try_send(MixerCommand::Add(FeedId(2), state))
        .unwrap();

    let before = (
        ALLOCATIONS.load(Ordering::Relaxed),
        FREES.load(Ordering::Relaxed),
    );
    COUNTING.with(|counting| counting.set(true));
    for block in 0..200i64 {
        mixer.render(&mut data, 5_000_000 + block * 10_000_000, 5_000_000);
    }
    COUNTING.with(|counting| counting.set(false));
    let after = (
        ALLOCATIONS.load(Ordering::Relaxed),
        FREES.load(Ordering::Relaxed),
    );

    assert_eq!(before, after, "render allocated or freed memory");
    // The removal really happened inside the counted blocks.
    assert!(retired.try_recv().is_ok(), "no feed was retired");
}
