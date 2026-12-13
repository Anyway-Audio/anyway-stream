//! The audio thread's side of the card: the clock and the copy between Core
//! Audio's buffers and the shared rings.
//!
//! Everything reached from GetZeroTimeStamp and the Begin/Do/End IO entries
//! keeps the audio-thread rule: no locks, no allocation, no formatting, no
//! system call other than reading the host clock.
use crate::abi::{now_ticks, CycleInfo, OP_READ_INPUT, OP_WRITE_MIX};
use crate::props::{STREAM_IN, STREAM_OUT};
use crate::state;
use paradiso_card_layout::{CardClock, CardTime, Region};
use std::cell::UnsafeCell;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// The card's one clock, made at Initialize. Plain data: whoever holds
/// `CLOCK_BUSY` may touch it.
struct ClockCell(UnsafeCell<Option<CardClock>>);
// SAFETY: only the holder of CLOCK_BUSY reads or writes the cell.
unsafe impl Sync for ClockCell {}

static CLOCK: ClockCell = ClockCell(UnsafeCell::new(None));
static CLOCK_BUSY: AtomicBool = AtomicBool::new(false);
/// Host ticks per second as f64 bits, read once at Initialize.
static TICKS_PER_SECOND: AtomicU64 = AtomicU64::new(0);

/// Waits for the clock. Not for the audio thread, which only ever tries.
fn hold_clock() {
    while CLOCK_BUSY
        .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        std::hint::spin_loop();
    }
}

/// Initialize: a new clock at frame 0 now, published to `region` at once so
/// an owner can read the card's line before the first zero timestamp.
pub fn start_clock(region: Region, ticks_per_second: f64) {
    TICKS_PER_SECOND.store(ticks_per_second.to_bits(), Ordering::Relaxed);
    let now = now_ticks();
    let mut clock = CardClock::new(now, ticks_per_second);
    let t = clock.advance(now, None);
    hold_clock();
    // SAFETY: CLOCK_BUSY is held.
    unsafe { *CLOCK.0.get() = Some(clock) };
    region.publish_card_time(t);
    CLOCK_BUSY.store(false, Ordering::Release);
}

/// Forgets the clock (for tests that start afresh).
pub fn stop_clock() {
    hold_clock();
    // SAFETY: CLOCK_BUSY is held.
    unsafe { *CLOCK.0.get() = None };
    CLOCK_BUSY.store(false, Ordering::Release);
}

/// GetZeroTimeStamp: the latest zero timestamp and the seed (the region's
/// generation), or None before Initialize. Whoever wins the clock advances it
/// toward the owner's target and publishes the result; a caller that loses
/// the race gets the last published one.
pub fn zero_timestamp() -> Option<(CardTime, u64)> {
    let region = state::region()?;
    let seed = u64::from(region.generation());
    if CLOCK_BUSY
        .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        return Some((region.card_time(), seed));
    }
    // SAFETY: CLOCK_BUSY is held.
    let t = match unsafe { &mut *CLOCK.0.get() } {
        Some(clock) => {
            let now = now_ticks();
            let tps = f64::from_bits(TICKS_PER_SECOND.load(Ordering::Relaxed));
            let t = clock.advance(now, region.target(now, tps));
            region.publish_card_time(t);
            t
        }
        None => region.card_time(),
    };
    CLOCK_BUSY.store(false, Ordering::Release);
    Some((t, seed))
}

/// The frame a cycle's sample time names (negative and NaN read as 0).
fn frame_of(sample_time: f64) -> u64 {
    sample_time as u64
}

/// DoIOOperation, in place on `buf`: WriteMix on the output stream copies
/// the mix into the output ring at the cycle's output sample time; ReadInput
/// on the input stream fills the buffer from the input ring at the input
/// sample time, silence where the ring holds nothing.
///
/// # Safety
/// `cycle` is null or a valid cycle info; `buf` is null or holds `frames`
/// interleaved frames at the stream's channel count.
pub unsafe fn do_io(stream: u32, op: u32, frames: u32, cycle: *const CycleInfo, buf: *mut c_void) {
    if cycle.is_null() || buf.is_null() {
        return;
    }
    let frames = frames as usize;
    match (op, stream) {
        (OP_WRITE_MIX, STREAM_OUT) => {
            let outputs = state::outputs();
            let Some(region) = state::region() else {
                return;
            };
            let gen = region.generation();
            // Counts of another generation make put_output do nothing.
            if region.channels().map(|(_, o)| o) != Some(outputs) {
                return;
            }
            let mix = std::slice::from_raw_parts(buf as *const f32, frames * outputs as usize);
            region.put_output(gen, frame_of((*cycle).output.sample), mix);
        }
        (OP_READ_INPUT, STREAM_IN) => {
            let inputs = state::inputs();
            let out = std::slice::from_raw_parts_mut(buf as *mut f32, frames * inputs as usize);
            match state::region() {
                Some(region) => {
                    let gen = region.generation();
                    if region.channels().map(|(i, _)| i) == Some(inputs) {
                        region.take_input(gen, frame_of((*cycle).input.sample), out);
                    } else {
                        out.fill(0.0);
                    }
                }
                None => out.fill(0.0),
            }
        }
        _ => {}
    }
}
