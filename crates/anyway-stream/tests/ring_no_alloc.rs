// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The thread that writes a ring and the one that reads it neither allocate,
//! free nor wait, while another thread adds channels and lets go of them,
//! which makes and frees their memory.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyway_stream::ring::{buffer_bytes, ring_of, ChannelSet};

mod common;
use common::counted;

#[global_allocator]
static ALLOCATOR: common::Counting = common::Counting;

const CHANNELS: usize = 8;
const FRAMES: usize = 48;

/// How often this thread gave up its processor of itself: it waited for
/// something. 0 where the system does not say.
fn waits() -> u64 {
    let status = std::fs::read_to_string("/proc/thread-self/status").unwrap_or_default();
    let line = status
        .lines()
        .find_map(|line| line.strip_prefix("voluntary_ctxt_switches:"));
    line.and_then(|n| n.trim().parse().ok()).unwrap_or(0)
}

/// Runs `work` for a second: its (allocations, frees), waits and rounds.
fn flat_out(mut work: impl FnMut()) -> ((usize, usize), u64, u64) {
    let mut rounds = 0;
    let before = waits();
    let counts = counted(|| {
        let began = Instant::now();
        while began.elapsed() < Duration::from_secs(1) {
            for _ in 0..64 {
                work();
                rounds += 1;
            }
        }
    });
    (counts, waits() - before, rounds)
}

#[test]
fn channels_come_and_go_with_no_allocation_or_wait_where_audio_runs() {
    // The count sees what it should.
    assert_eq!(
        counted(|| drop(std::hint::black_box(vec![0u8; 64]))),
        (1, 1)
    );
    let (mut writer, mut reader) = ring_of(CHANNELS, 4_096, ChannelSet::of([0])).unwrap();
    let channels = writer.channels();
    let one = buffer_bytes();
    let stop = Arc::new(AtomicBool::new(false));
    let stopping = stop.clone();
    let asks = std::thread::spawn(move || {
        let (mut turns, mut most, mut freed) = (0u32, 0, 0);
        while !stopping.load(Ordering::Relaxed) {
            channels.set(ChannelSet::ALL).unwrap();
            most = buffer_bytes().max(most);
            channels.set(ChannelSet::of([0])).unwrap();
            freed += u32::from(buffer_bytes() == one);
            turns += 1;
        }
        channels.set(ChannelSet::of([0])).unwrap();
        (turns, most, freed)
    });
    let writing = std::thread::spawn(move || {
        let packet = [0.5f32; FRAMES * CHANNELS];
        let mut at = 0u32;
        flat_out(|| {
            writer.put(at, &packet);
            at = at.wrapping_add(FRAMES as u32);
        })
    });
    let mut out = [0f32; FRAMES * CHANNELS];
    let (mut kept, mut silent) = (0u64, 0u64);
    let read = flat_out(|| {
        let Some(head) = reader.head() else { return };
        reader.read(head.wrapping_sub(1_000), &mut out);
        for frame in out.as_chunks::<CHANNELS>().0 {
            kept += u64::from(frame[0] == 0.5);
            silent += u64::from(frame[1] == 0.0);
        }
    });
    let wrote = writing.join().unwrap();
    stop.store(true, Ordering::Relaxed);
    let (turns, most, freed) = asks.join().unwrap();
    println!("measured: written {wrote:?}, read {read:?}, {turns} turns, freed at once in {freed}");
    for (counts, waits, rounds) in [wrote, read] {
        assert_eq!(counts, (0, 0));
        assert_eq!(waits, 0, "of {rounds} rounds");
        assert!(rounds > 1_000, "{rounds}");
    }
    assert!(kept > 0 && silent > 0, "{kept} {silent}");
    assert_eq!(most, one + 7 * 4_096 * 4, "all were held");
    assert!(freed > 0 && turns > 10, "{freed} of {turns}");
    assert_eq!(buffer_bytes(), one, "and given back");
}
