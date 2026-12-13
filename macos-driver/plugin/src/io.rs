// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The audio thread's side of the card: the clock and the copy between Core
//! Audio's buffers and the shared rings.
//!
//! Everything reached from GetZeroTimeStamp and the Begin/Do/End IO entries
//! keeps the audio-thread rule: no locks, no allocation, no formatting, no
//! system call other than reading the host clock.
use crate::abi::{now_ticks, CycleInfo, OP_READ_INPUT, OP_WRITE_MIX};
use crate::props::{STREAM_IN, STREAM_OUT};
use crate::state;
use paradiso_card_layout::{CardClock, Region};
use std::cell::UnsafeCell;
use std::ffi::c_void;
use std::sync::atomic::{fence, AtomicBool, AtomicU64, Ordering};

/// The card's one clock, made at Initialize. Plain data: whoever holds
/// `CLOCK_BUSY` may touch it.
struct ClockCell(UnsafeCell<Option<CardClock>>);
// SAFETY: only the holder of CLOCK_BUSY reads or writes the cell.
unsafe impl Sync for ClockCell {}

static CLOCK: ClockCell = ClockCell(UnsafeCell::new(None));
static CLOCK_BUSY: AtomicBool = AtomicBool::new(false);
/// Host ticks per second as f64 bits, read once at Initialize.
static TICKS_PER_SECOND: AtomicU64 = AtomicU64::new(0);
/// The seed GetZeroTimeStamp hands Core Audio: private to the plug-in, so
/// nothing written to the shared memory can change it. It changes only in
/// PerformDeviceConfigurationChange (`new_timeline`).
static SEED: AtomicU64 = AtomicU64::new(FIRST_SEED);
const FIRST_SEED: u64 = 1;

/// A new seed for the zero timestamps. Only PerformDeviceConfigurationChange
/// calls this, with IO stopped.
pub(crate) fn new_timeline() {
    SEED.fetch_add(1, Ordering::Relaxed);
}

/// The last zero timestamp the plug-in returned, for a caller that loses the
/// clock: whatever the region holds may be half written by the winner, and
/// Core Audio must never get a timestamp that jumps back.
///
/// Only the clock's holder writes, round the slots: slot `seq % SLOTS`, then
/// `LAST_SEQ = seq`. A slot's stamp is the sequence number of the write it
/// holds, 0 while being written. A read is whole when the stamp is the newest
/// sequence number before and after it; it fails only if the holder wrote all
/// the slots again meanwhile.
struct LastZero {
    stamp: AtomicU64,
    frame: AtomicU64,
    host: AtomicU64,
}
impl LastZero {
    const fn new() -> LastZero {
        LastZero {
            stamp: AtomicU64::new(0),
            frame: AtomicU64::new(0),
            host: AtomicU64::new(0),
        }
    }
}
const SLOTS: usize = 4;
/// Read attempts before a loser settles for the newest slot as it stands.
const LAST_TRIES: u32 = 4;
static LAST: [LastZero; SLOTS] = [const { LastZero::new() }; SLOTS];
/// Sequence number of the newest write; 0 before the first.
static LAST_SEQ: AtomicU64 = AtomicU64::new(0);

/// Records a zero timestamp. Only the clock's holder calls this.
fn remember(frame: u64, host: u64) {
    let seq = LAST_SEQ.load(Ordering::Relaxed) + 1;
    let slot = &LAST[seq as usize % SLOTS];
    slot.stamp.store(0, Ordering::Relaxed);
    fence(Ordering::Release);
    slot.frame.store(frame, Ordering::Relaxed);
    slot.host.store(host, Ordering::Relaxed);
    slot.stamp.store(seq, Ordering::Release);
    LAST_SEQ.store(seq, Ordering::Release);
}

/// The newest recorded zero timestamp as (frame, host). If every try met a
/// slot being rewritten (the holder went round all the slots LAST_TRIES
/// times during this call), the newest slot as it stands.
fn last_zero() -> (u64, u64) {
    for _ in 0..LAST_TRIES {
        let seq = LAST_SEQ.load(Ordering::Acquire);
        let slot = &LAST[seq as usize % SLOTS];
        if slot.stamp.load(Ordering::Acquire) == seq {
            let read = (slot.frame.load(Ordering::Relaxed), slot.host.load(Ordering::Relaxed));
            fence(Ordering::Acquire);
            if slot.stamp.load(Ordering::Relaxed) == seq {
                return read;
            }
        }
        std::hint::spin_loop();
    }
    let slot = &LAST[LAST_SEQ.load(Ordering::Acquire) as usize % SLOTS];
    (slot.frame.load(Ordering::Relaxed), slot.host.load(Ordering::Relaxed))
}

/// Waits for the clock. Not for the audio thread, which only ever tries.
pub(crate) fn hold_clock() {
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
    remember(t.frame, t.host_ticks);
    CLOCK_BUSY.store(false, Ordering::Release);
}

pub(crate) fn release_clock() {
    CLOCK_BUSY.store(false, Ordering::Release);
}

/// Forgets the clock (for tests that start afresh).
pub fn stop_clock() {
    hold_clock();
    // SAFETY: CLOCK_BUSY is held.
    unsafe { *CLOCK.0.get() = None };
    LAST_SEQ.store(0, Ordering::Relaxed);
    for slot in &LAST {
        slot.stamp.store(0, Ordering::Relaxed);
        slot.frame.store(0, Ordering::Relaxed);
        slot.host.store(0, Ordering::Relaxed);
    }
    SEED.store(FIRST_SEED, Ordering::Relaxed);
    CLOCK_BUSY.store(false, Ordering::Release);
}

/// GetZeroTimeStamp: the latest zero timestamp as (frame, host), and the
/// plug-in's private seed; None before Initialize. Whoever wins the clock
/// advances it toward the owner's target, publishes the result and records
/// it; a caller that loses the race gets the last one recorded. Of the
/// shared memory only the owner's target is read here, and the clock clamps
/// and slew-limits what it does with it.
pub fn zero_timestamp() -> Option<(u64, u64, u64)> {
    let region = state::region()?;
    let seed = SEED.load(Ordering::Relaxed);
    if CLOCK_BUSY
        .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        let (frame, host) = last_zero();
        return Some((frame, host, seed));
    }
    // SAFETY: CLOCK_BUSY is held.
    let (frame, host) = match unsafe { &mut *CLOCK.0.get() } {
        Some(clock) => {
            let now = now_ticks();
            let tps = f64::from_bits(TICKS_PER_SECOND.load(Ordering::Relaxed));
            let t = clock.advance(now, region.target(now, tps));
            region.publish_card_time(t);
            remember(t.frame, t.host_ticks);
            (t.frame, t.host_ticks)
        }
        None => last_zero(),
    };
    CLOCK_BUSY.store(false, Ordering::Release);
    Some((frame, host, seed))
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
