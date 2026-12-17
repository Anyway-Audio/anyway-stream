// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! A playout renders on a sound card's real-time thread: once it is
//! built, rendering a block neither allocates nor frees, at any source and
//! output rate it takes (halfband stages included) and at blocks up to `MAX_BLOCK_FRAMES` card frames
//! (8192). Before this test, a 4:1 rate (176.4 or 192 kHz on a 44.1 or
//! 48 kHz card) with 4096-frame blocks asked for memory in every playout's
//! first such block.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use paradiso::playout::{FrameSource, Playout};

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

/// A tone at every position, as a ring full of audio would read.
struct Tone {
    channels: usize,
    rate: f64,
    /// Whether it says what it holds, so that a playout keeps halved
    /// audio between blocks.
    tells: bool,
}

impl FrameSource for Tone {
    fn read_frames(&mut self, position: u32, out: &mut [f32]) {
        for (index, frame) in out.chunks_exact_mut(self.channels).enumerate() {
            let t = position.wrapping_add(index as u32) as f64 / self.rate;
            frame.fill((std::f64::consts::TAU * 997.0 * t).sin() as f32 * 0.5);
        }
    }

    fn newest(&mut self) -> Option<u32> {
        // Every frame the blocks read is held.
        self.tells.then_some(1 << 30)
    }

    fn generation(&mut self) -> Option<u64> {
        self.tells.then_some(0)
    }
}

/// Allocations and frees over `blocks` blocks of `block` card frames, after
/// one block of 64 to warm up (what a first block may set up once is not
/// the question).
fn render_counts(
    stream_rate: u32,
    card_rate: u32,
    block: usize,
    blocks: usize,
    tells: bool,
    pace: f64,
) -> (usize, usize) {
    let channels = 2;
    let mut playout = Playout::new(channels, stream_rate, card_rate);
    let mut source = Tone {
        channels,
        rate: stream_rate as f64,
        tells,
    };
    // The target moves at `pace` times the nominal ratio: at 1.002 the
    // steering is pushed to its limit (+1,000 ppm), the fastest read the
    // reserve is sized for.
    let step = stream_rate as f64 / card_rate as f64 * pace;
    let mut out = vec![0f32; 64 * channels];
    let start = 1_000_000.0;
    playout.render(&mut source, (start as u32, 0.0), &mut out);
    let mut position = start + 64.0 * step;
    let mut out = vec![0f32; block * channels];
    counted(|| {
        for _ in 0..blocks {
            let whole = position.floor();
            playout.render(&mut source, (whole as u32, position - whole), &mut out);
            position += block as f64 * step;
        }
    })
}

#[test]
fn rendering_allocates_nothing_at_any_rate_pair_and_block_up_to_the_largest() {
    // The count sees what it should.
    assert_eq!(
        counted(|| drop(std::hint::black_box(vec![0u8; 64]))),
        (1, 1)
    );
    // Every stream rate, and capture cards' rates up to 768 kHz (one to
    // four halfband stages ahead of the kernel).
    let rates = [
        44_100, 48_000, 88_200, 96_000, 176_400, 192_000, 352_800, 384_000, 705_600, 768_000,
    ];
    let mut failed = Vec::new();
    for stream in rates {
        // Cards under 44.1 kHz too: a 44.1 or 48 kHz stream is halved for
        // them.
        for card in [16_000, 22_050, 32_000, 44_100, 48_000, 96_000] {
            for block in [32, 512, 4096, paradiso::playout::MAX_BLOCK_FRAMES] {
                for tells in [false, true] {
                    let counts = render_counts(stream, card, block, 4, tells, 1.0);
                    if counts != (0, 0) {
                        failed.push(format!(
                            "a {stream} Hz stream on a {card} Hz card, {block}-frame blocks, \
                             kept halved audio {tells}: {counts:?}"
                        ));
                    }
                }
            }
        }
    }
    assert!(failed.is_empty(), "{failed:#?}");
}

#[test]
fn rendering_allocates_nothing_with_the_steering_at_its_limit() {
    // Blocks of the largest size, the target running 0.2% fast, for long
    // enough that the steering reaches its +1,000 ppm limit before the
    // counted blocks.
    let mut failed = Vec::new();
    for (stream, card) in [
        (192_000, 44_100),
        (768_000, 44_100),
        (176_400, 48_000),
        (48_000, 48_000),
    ] {
        for tells in [false, true] {
            let counts = render_counts_steered(stream, card, tells);
            if counts != (0, 0) {
                failed.push(format!(
                    "{stream} Hz on {card} Hz, kept {tells}: {counts:?}"
                ));
            }
        }
    }
    assert!(failed.is_empty(), "{failed:#?}");
}

fn render_counts_steered(stream_rate: u32, card_rate: u32, tells: bool) -> (usize, usize) {
    let channels = 1;
    let block = paradiso::playout::MAX_BLOCK_FRAMES;
    let mut playout = Playout::new(channels, stream_rate, card_rate);
    let mut source = Tone {
        channels,
        rate: stream_rate as f64,
        tells,
    };
    let step = stream_rate as f64 / card_rate as f64 * 1.002;
    let mut out = vec![0f32; block * channels];
    let mut target = 1_000_000.0f64;
    let mut render = |playout: &mut Playout, target: f64, out: &mut [f32]| {
        let whole = target.floor();
        playout.render(&mut source, (whole as u32, target - whole), out);
    };
    // Settle at the limit (the integral reaches it in a few seconds).
    for _ in 0..(20.0 * card_rate as f64 / block as f64) as usize {
        render(&mut playout, target, &mut out);
        target += block as f64 * step;
    }
    assert!(
        playout.stats().correction_ppm >= 999.0,
        "{stream_rate} on {card_rate}: {} ppm",
        playout.stats().correction_ppm
    );
    counted(|| {
        for _ in 0..4 {
            render(&mut playout, target, &mut out);
            target += block as f64 * step;
        }
    })
}
