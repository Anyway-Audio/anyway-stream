// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! A send's packets are made on a real-time thread: once a capture source
//! is built, filling a packet from it neither allocates nor frees.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use paradiso::capture::{self, CaptureSource, DEFAULT_CAPTURE_DELAY_MS};
use paradiso::clock::{ClockModel, MediaClock};
use paradiso::send_session::PacketSource;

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
fn a_capture_source_allocates_nothing() {
    // The count sees what it should.
    assert_eq!(
        counted(|| drop(std::hint::black_box(vec![0u8; 64]))),
        (1, 1)
    );

    // A 6-channel card at 44.1 kHz, so the audio is resampled, and a pick
    // of three of its channels out of order.
    let (mut writer, reader) = capture::buffer(6, 44_100, 88_200);
    let block = vec![0.25f32; 441 * 6];
    let mut source =
        CaptureSource::new(reader, 6, 44_100, &[5, 0, 2], DEFAULT_CAPTURE_DELAY_MS).unwrap();
    let model = ClockModel::fixed(0, 0);
    let media = MediaClock {
        sample_rate: 48_000,
        offset: 0,
    };
    let mut samples = vec![0f32; 48 * 3];
    // Packets before any audio, then with it arriving between them, as a
    // card's callback would deliver it.
    let mut fill = |from: i64, to: i64, writer: &mut capture::CaptureWriter| {
        for packet in from..to {
            if packet % 10 == 0 {
                writer.write(&block, packet * 1_000_000);
            }
            source.fill(packet * 48, &model, &media, &mut samples);
        }
    };
    // From the first packet on: nothing is set aside lazily.
    let (allocations, frees) = counted(|| fill(0, 2_000, &mut writer));
    assert_eq!((allocations, frees), (0, 0));
    assert!(
        samples.iter().all(|s| (s - 0.25).abs() < 1e-3),
        "{samples:?}"
    );
}

#[test]
fn a_capture_source_allocates_nothing_at_the_extremes() {
    let model = ClockModel::fixed(0, 0);
    let media = MediaClock {
        sample_rate: 48_000,
        offset: 0,
    };
    // The fastest card taken, a pick of eight, with audio arriving.
    let (mut writer, reader) = capture::buffer(2, 768_000, 768_000);
    let block = vec![0.5f32; 7_680 * 2];
    writer.write(&block, 0);
    let mut source =
        CaptureSource::new(reader, 2, 768_000, &[0, 1, 0, 1, 0, 1, 0, 1], 0.0).unwrap();
    let mut samples = vec![0f32; 48 * 8];
    // Packets in order, then jumps forward and back that make it resync,
    // and packets far outside what the buffer holds.
    let frames: Vec<i64> = (0..100)
        .map(|p| p * 48)
        .chain([480_000, 48, i64::from(u32::MAX) * 7, -1_000_000, 96])
        .collect();
    let (allocations, frees) = counted(|| {
        for &frame in &frames {
            source.fill(frame, &model, &media, &mut samples);
        }
    });
    assert_eq!((allocations, frees), (0, 0));
    // A packet of the wrong length, which a release build sends as
    // silence (a debug build panics: see the capture module's tests).
    if !cfg!(debug_assertions) {
        let mut wrong = vec![0f32; 48 * 3];
        let (allocations, frees) = counted(|| {
            source.fill(4_800, &model, &media, &mut wrong);
        });
        assert_eq!((allocations, frees), (0, 0));
        assert_eq!(source.mismatched_packets(), 1);
    }
}

#[test]
fn a_capture_source_for_a_stream_allocates_nothing_at_its_widest_packet() {
    let model = ClockModel::fixed(0, 0);
    // The fastest card taken feeding a 44.1 kHz stream in 4 ms packets
    // (192 frames): the most card audio one packet reads (about 3,350
    // frames, with the resampler's reach); and a 96 kHz card feeding a
    // 96 kHz stream, where only the clocks' difference is steered out.
    for (card, stream, packet) in [(768_000, 44_100, 192), (96_000, 96_000, 96)] {
        let media = MediaClock {
            sample_rate: stream,
            offset: 0,
        };
        let (mut writer, reader) = capture::buffer(2, card, card as usize);
        let block = vec![0.5f32; card as usize / 100 * 2];
        writer.write(&block, 0);
        let mut source =
            CaptureSource::for_stream(reader, 2, card, &[0, 1], 0.0, stream, packet).unwrap();
        let mut samples = vec![0f32; packet as usize * 2];
        let frames: Vec<i64> = (0..100)
            .map(|p| p * packet as i64)
            .chain([stream as i64 * 10, 48, -1_000_000])
            .collect();
        let (allocations, frees) = counted(|| {
            for &frame in &frames {
                source.fill(frame, &model, &media, &mut samples);
            }
        });
        assert_eq!((allocations, frees), (0, 0), "{card} -> {stream}");
    }
}
