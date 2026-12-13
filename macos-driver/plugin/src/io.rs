// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The audio thread's side of the card: the clock and the copy between Core
//! Audio's buffers and the shared rings.
//!
//! Everything reached from GetZeroTimeStamp and the Begin/Do/End IO entries
//! keeps the audio-thread rule: no locks, no allocation, no formatting, no
//! system call other than reading the host clock.
//!
//! # Who steps the clock
//!
//! The clock moves in two ways: GetZeroTimeStamp (Core Audio's IO threads,
//! while a program runs IO) and the ticker (`ticker.rs`, a plain thread
//! that runs from Initialize, for when none does). The rule between them:
//!
//! - `CLOCK_BUSY` is the one claim on the clock. Its holder, and only its
//!   holder, steps the `CardClock`, publishes the card time to the region
//!   (the card-time seqlock has this one writer) and records the zero
//!   timestamp in `LAST`. Each holder reads the host clock after taking
//!   the claim and lets go of it before returning.
//! - GetZeroTimeStamp and the ticker only ever try for it, once, with a
//!   compare-exchange. A GetZeroTimeStamp that loses returns the last
//!   recorded zero timestamp (never older than one it returned before); a
//!   ticker that loses does nothing until its next wake. Neither ever
//!   waits for the other. A holder keeps the claim for one step of the
//!   clock, a few hundred float operations, unless the scheduler preempts
//!   it there; a loser meanwhile still gets a valid zero timestamp.
//! - The ticker gives way while IO runs: it does not try for the claim
//!   while a program has IO started, unless the latest zero timestamp is
//!   more than [`IO_SILENT_PERIODS`] old (Core Audio stopped asking).
//! - Initialize, the reset and PerformDeviceConfigurationChange wait for
//!   the claim (`hold_clock`): none of them is on an IO thread.
//!
//! No period is stepped twice or skipped whatever the interleaving: there
//! is one `CardClock`, changed only under the claim, and
//! `CardClock::advance` steps exactly the periods that ended between its
//! latest zero timestamp and the host time given, and returns at once
//! when none did (or the host time given is earlier). Which holder steps a
//! period, and how many calls it takes, does not change the result: the
//! clock's own tests show it is the same, period for period, at any
//! cadence (up to its 64-period limit, which the ticker's wake every
//! quarter period keeps far off in normal running).
use crate::abi::{now_ticks, CycleInfo, OP_READ_INPUT, OP_WRITE_MIX};
use crate::props::{STREAM_IN, STREAM_OUT};
use crate::state;
use paradiso_card_layout::{CardClock, Region, SAMPLE_RATE, ZERO_PERIOD};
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
/// A host time a test set in place of the host clock; 0 for the real one.
static TEST_NOW: AtomicU64 = AtomicU64::new(0);

/// The host clock the card's clock runs on: the real one, unless a test
/// set its own. One atomic load more than `now_ticks`.
fn host_now() -> u64 {
    match TEST_NOW.load(Ordering::Relaxed) {
        0 => now_ticks(),
        t => t,
    }
}

/// Sets the host time the clock reads (None: the real host clock again).
pub(crate) fn set_test_now(t: Option<u64>) {
    TEST_NOW.store(t.unwrap_or(0), Ordering::Relaxed);
}
/// The seed GetZeroTimeStamp hands Core Audio: private to the plug-in, so
/// nothing written to the shared memory can change it. It changes only in
/// PerformDeviceConfigurationChange (`new_timeline`).
static SEED: AtomicU64 = AtomicU64::new(FIRST_SEED);
const FIRST_SEED: u64 = 1;

/// A new seed for the zero timestamps. Only PerformDeviceConfigurationChange
/// calls this, with IO stopped and the clock held.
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
/// The holder is done in microseconds; past a few spins this yields, so a
/// holder that was preempted gets the core back.
pub(crate) fn hold_clock() {
    let mut spins = 0u32;
    while CLOCK_BUSY
        .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        spins = spins.saturating_add(1);
        if spins < 64 {
            std::hint::spin_loop();
        } else {
            std::thread::yield_now();
        }
    }
}

/// The claim on the clock, let go when dropped (on a panic too).
struct Claim;
impl Drop for Claim {
    fn drop(&mut self) {
        CLOCK_BUSY.store(false, Ordering::Release);
    }
}

/// The claim if nobody holds it; never waits. (A `Claim` is made only
/// once taken: dropping one lets the claim go, whoever holds it.)
fn try_claim() -> Option<Claim> {
    match CLOCK_BUSY.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed) {
        Ok(_) => Some(Claim),
        Err(_) => None,
    }
}

/// While a program has IO started, the ticker steps the clock only once
/// the latest zero timestamp is this many zero periods old: Core Audio asks
/// for one every IO cycle, so it has stopped asking.
pub(crate) const IO_SILENT_PERIODS: f64 = 2.0;

/// The ticker's step: brings the clock up to now, toward the owner's
/// target, and publishes and records the zero timestamp if it moved, as
/// GetZeroTimeStamp does. Gives way while IO runs (see the module notes)
/// and when the clock is held. No locks, no allocation.
pub(crate) fn tick() {
    let Some(region) = state::region() else {
        return;
    };
    let tps = f64::from_bits(TICKS_PER_SECOND.load(Ordering::Relaxed));
    if state::io_running() {
        let (_, latest) = last_zero();
        let silent = IO_SILENT_PERIODS * ZERO_PERIOD as f64 * tps / SAMPLE_RATE as f64;
        if (host_now().saturating_sub(latest) as f64) < silent {
            return;
        }
    }
    let Some(_claim) = try_claim() else {
        return;
    };
    // SAFETY: the claim is held.
    let Some(clock) = (unsafe { &mut *CLOCK.0.get() }) else {
        return;
    };
    let now = host_now();
    let t = clock.advance(now, region.target(now, tps));
    // Under the claim this reads the holder's own latest record, whole.
    if last_zero() != (t.frame, t.host_ticks) {
        region.publish_card_time(t);
        remember(t.frame, t.host_ticks);
    }
}

/// Initialize: a new clock at frame 0 now, published to `region` at once so
/// an owner can read the card's line before the first zero timestamp.
pub fn start_clock(region: Region, ticks_per_second: f64) {
    TICKS_PER_SECOND.store(ticks_per_second.to_bits(), Ordering::Relaxed);
    let now = host_now();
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
            let now = host_now();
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
