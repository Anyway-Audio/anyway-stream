// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The audio thread's side of the card: the clock and the copy between Core
//! Audio's buffers and the shared rings.
//!
//! Everything reached from GetZeroTimeStamp and the Begin/Do/End IO entries
//! keeps the audio-thread rule: no locks, no allocation, no formatting, no
//! system call other than reading the host clock.
//!
//! One exception, on purpose: DoIOOperation may wake the ticker
//! ([`nudge_ticker`]). While the memory's name is out and the last look at
//! the console is over [`LOOK_STALE_NS`] old, it signals the ticker's
//! semaphore, at most once every [`NUDGE_EVERY_NS`] across all IO threads:
//! no lock, no wait, no allocation, at most one kernel call (the
//! semaphore's signal, which wakes the ticker if it waits). A timer the
//! system lets slip then cannot leave the user at the screen without a
//! look while audio runs.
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
//!   the claim (`Claim::wait`): none of them is on an IO thread.
//! - The claim is a `Claim` value in every case: made only once the flag
//!   is taken, letting it go only in its `Drop`.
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
use anyway_card_layout::{CardClock, CardTime, Region, SAMPLE_RATE, ZERO_PERIOD};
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
/// Only with the `test-hooks` feature, which the bundle is built without.
#[cfg(feature = "test-hooks")]
static TEST_NOW: AtomicU64 = AtomicU64::new(0);

/// The host clock the card's clock runs on: the real one, unless a test
/// set its own (test-hooks builds only).
#[cfg(feature = "test-hooks")]
fn host_now() -> u64 {
    match TEST_NOW.load(Ordering::Relaxed) {
        0 => now_ticks(),
        t => t,
    }
}

/// The host clock the card's clock runs on.
#[cfg(not(feature = "test-hooks"))]
fn host_now() -> u64 {
    now_ticks()
}

/// The host clock the card's clock runs on, in nanoseconds; 0 before
/// Initialize. Not for the audio path (it divides).
pub(crate) fn host_nanos() -> u64 {
    let tps = f64::from_bits(TICKS_PER_SECOND.load(Ordering::Relaxed));
    if tps > 0.0 {
        (host_now() as f64 * 1e9 / tps) as u64
    } else {
        0
    }
}

/// The host time (ticks) from which the audio path moves no audio to or
/// from the memory: the console guard's lease (`state::publish_lease`);
/// u64::MAX while it is not held.
static LEASE_UNTIL: AtomicU64 = AtomicU64::new(u64::MAX);

/// Sets the lease to end at `until_ns` (host nanoseconds; None: not held).
/// Not for the audio path (it divides).
pub(crate) fn set_lease(until_ns: Option<u64>) {
    let tps = f64::from_bits(TICKS_PER_SECOND.load(Ordering::Relaxed));
    let ticks = match until_ns {
        Some(ns) if tps > 0.0 => (ns as f64 * tps / 1e9) as u64,
        _ => u64::MAX,
    };
    LEASE_UNTIL.store(ticks, Ordering::Release);
}

/// Whether the lease holds now: one atomic load and a read of the host
/// clock, so safe on the audio thread.
pub(crate) fn lease_holds() -> bool {
    host_now() < LEASE_UNTIL.load(Ordering::Acquire)
}

/// How old the last look may be before DoIOOperation wakes the ticker.
pub(crate) const LOOK_STALE_NS: u64 = 100_000_000;
/// DoIOOperation wakes the ticker at most this often (the usual wake).
pub(crate) const NUDGE_EVERY_NS: u64 = 85_000_000;
/// The two above in host ticks, set at Initialize.
static LOOK_STALE_TICKS: AtomicU64 = AtomicU64::new(u64::MAX);
static NUDGE_EVERY_TICKS: AtomicU64 = AtomicU64::new(u64::MAX);
/// Host time (ticks) of the last look at the console, and of the last
/// time DoIOOperation woke the ticker.
static LOOKED_AT: AtomicU64 = AtomicU64::new(0);
static NUDGED_AT: AtomicU64 = AtomicU64::new(0);

/// DoIOOperation calls, and those the lease held (silence), since the
/// counts were last taken (`take_io_counts`).
static IO_CALLS: AtomicU64 = AtomicU64::new(0);
static IO_HELD: AtomicU64 = AtomicU64::new(0);

/// A look at the console has just been made (not for the audio path).
pub(crate) fn looked() {
    LOOKED_AT.store(host_now(), Ordering::Relaxed);
}

/// (DoIOOperation calls, of which held) since the last time; starts again from 0.
pub(crate) fn take_io_counts() -> (u64, u64) {
    (
        IO_CALLS.swap(0, Ordering::Relaxed),
        IO_HELD.swap(0, Ordering::Relaxed),
    )
}

/// The audio path's one exception to its rule (see the module notes):
/// wakes the ticker if the last look is stale, at most once every
/// [`NUDGE_EVERY_NS`]. Atomics only, and at most one semaphore signal.
fn nudge_ticker(now: u64) {
    if LEASE_UNTIL.load(Ordering::Relaxed) == u64::MAX {
        return; // the name is out to nobody: no look is needed
    }
    if now.saturating_sub(LOOKED_AT.load(Ordering::Relaxed))
        < LOOK_STALE_TICKS.load(Ordering::Relaxed)
    {
        return;
    }
    let last = NUDGED_AT.load(Ordering::Relaxed);
    if now.saturating_sub(last) < NUDGE_EVERY_TICKS.load(Ordering::Relaxed) {
        return;
    }
    if NUDGED_AT
        .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
        .is_ok()
    {
        crate::ticker::signal();
    }
}

/// Moves the test's host time on by `ticks` (from the host clock if none is set).
#[cfg(feature = "test-hooks")]
pub(crate) fn advance_test_now(ticks: u64) {
    TEST_NOW.store(host_now().saturating_add(ticks), Ordering::Relaxed);
}

/// Sets the host time the clock reads (None: the real host clock again).
#[cfg(feature = "test-hooks")]
pub(crate) fn set_test_now(t: Option<u64>) {
    TEST_NOW.store(t.unwrap_or(0), Ordering::Relaxed);
}

/// Times the ticker reached its step, and times it took the claim and
/// moved the clock, for tests (test-hooks builds only).
#[cfg(feature = "test-hooks")]
pub(crate) static TICKER_WAKES: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "test-hooks")]
pub(crate) static TICKER_STEPS: AtomicU64 = AtomicU64::new(0);
/// Callers waiting in `Claim::wait` now, for tests (test-hooks builds only).
#[cfg(feature = "test-hooks")]
pub(crate) static CLAIM_WAITERS: AtomicU64 = AtomicU64::new(0);

/// Counts one more of a test counter (nothing without test-hooks).
macro_rules! count {
    ($counter:ident, $op:ident) => {
        #[cfg(feature = "test-hooks")]
        $counter.$op(1, Ordering::Relaxed);
    };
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
            let read = (
                slot.frame.load(Ordering::Relaxed),
                slot.host.load(Ordering::Relaxed),
            );
            fence(Ordering::Acquire);
            if slot.stamp.load(Ordering::Relaxed) == seq {
                return read;
            }
        }
        std::hint::spin_loop();
    }
    let slot = &LAST[LAST_SEQ.load(Ordering::Acquire) as usize % SLOTS];
    (
        slot.frame.load(Ordering::Relaxed),
        slot.host.load(Ordering::Relaxed),
    )
}

/// The claim on the clock (`CLOCK_BUSY`). Whoever holds a `Claim` may
/// touch `CLOCK`, publish the card time and record into `LAST`; dropping
/// it lets the claim go (on a panic too). This is the only place the flag
/// is set false, and a `Claim` exists only once the flag was taken.
#[must_use = "the claim is let go when this is dropped"]
pub struct Claim(());

impl Claim {
    /// The claim if nobody holds it; never waits. GetZeroTimeStamp and the
    /// ticker take it only this way.
    fn try_take() -> Option<Claim> {
        match CLOCK_BUSY.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed) {
            Ok(_) => Some(Claim(())),
            Err(_) => None,
        }
    }

    /// Waits for the claim. Not for the audio thread, which only ever
    /// tries. A holder is done in microseconds; past a few spins this
    /// yields, so a holder that was preempted gets the core back.
    pub(crate) fn wait() -> Claim {
        if let Some(claim) = Claim::try_take() {
            return claim;
        }
        count!(CLAIM_WAITERS, fetch_add);
        let mut spins = 0u32;
        let claim = loop {
            if let Some(claim) = Claim::try_take() {
                break claim;
            }
            spins = spins.saturating_add(1);
            if spins < 64 {
                std::hint::spin_loop();
            } else {
                std::thread::yield_now();
            }
        };
        count!(CLAIM_WAITERS, fetch_sub);
        claim
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        CLOCK_BUSY.store(false, Ordering::Release);
    }
}

/// Under the claim: steps the clock up to now toward the owner's target
/// and gives the latest zero timestamp, published to the region and
/// recorded always (`republish_unchanged`) or only when it moved. None
/// before Initialize.
fn step_and_record(_claim: &Claim, region: Region, republish_unchanged: bool) -> Option<CardTime> {
    // SAFETY: the claim is held.
    let clock = unsafe { &mut *CLOCK.0.get() }.as_mut()?;
    let now = host_now();
    let tps = f64::from_bits(TICKS_PER_SECOND.load(Ordering::Relaxed));
    let t = clock.advance(now, region.target(now, tps));
    // Under the claim this reads the holder's own latest record, whole.
    if republish_unchanged || last_zero() != (t.frame, t.host_ticks) {
        region.publish_card_time(t);
        remember(t.frame, t.host_ticks);
    }
    Some(t)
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
    count!(TICKER_WAKES, fetch_add);
    let Some(region) = state::region() else {
        return;
    };
    if state::io_running() {
        let tps = f64::from_bits(TICKS_PER_SECOND.load(Ordering::Relaxed));
        let (_, latest) = last_zero();
        let silent = IO_SILENT_PERIODS * ZERO_PERIOD as f64 * tps / SAMPLE_RATE as f64;
        if (host_now().saturating_sub(latest) as f64) < silent {
            return;
        }
    }
    let Some(claim) = Claim::try_take() else {
        return;
    };
    let before = last_zero();
    if let Some(t) = step_and_record(&claim, *region, false) {
        if (t.frame, t.host_ticks) != before {
            count!(TICKER_STEPS, fetch_add);
        }
    }
}

/// Initialize: a new clock at frame 0 now, published to `region` at once so
/// an owner can read the card's line before the first zero timestamp.
pub fn start_clock(region: Region, ticks_per_second: f64) {
    TICKS_PER_SECOND.store(ticks_per_second.to_bits(), Ordering::Relaxed);
    let ticks = |ns: u64| (ns as f64 * ticks_per_second / 1e9) as u64;
    LOOK_STALE_TICKS.store(ticks(LOOK_STALE_NS), Ordering::Relaxed);
    NUDGE_EVERY_TICKS.store(ticks(NUDGE_EVERY_NS), Ordering::Relaxed);
    let now = host_now();
    LOOKED_AT.store(now, Ordering::Relaxed);
    NUDGED_AT.store(0, Ordering::Relaxed);
    let mut clock = CardClock::new(now, ticks_per_second);
    let t = clock.advance(now, None);
    let _claim = Claim::wait();
    // SAFETY: the claim is held.
    unsafe { *CLOCK.0.get() = Some(clock) };
    region.publish_card_time(t);
    remember(t.frame, t.host_ticks);
}

/// A rotation: the card's clock carries on into the new `region`, its
/// time published there at once (the new memory has no owner's target, as
/// after a restart). Not for the audio thread: it waits for the claim.
pub fn adopt_region(region: Region) {
    let claim = Claim::wait();
    let _ = step_and_record(&claim, region, true);
}

/// Forgets the clock (for tests that start afresh).
pub fn stop_clock() {
    let _claim = Claim::wait();
    // SAFETY: the claim is held.
    unsafe { *CLOCK.0.get() = None };
    LAST_SEQ.store(0, Ordering::Relaxed);
    for slot in &LAST {
        slot.stamp.store(0, Ordering::Relaxed);
        slot.frame.store(0, Ordering::Relaxed);
        slot.host.store(0, Ordering::Relaxed);
    }
    SEED.store(FIRST_SEED, Ordering::Relaxed);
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
    let Some(claim) = Claim::try_take() else {
        let (frame, host) = last_zero();
        return Some((frame, host, seed));
    };
    let (frame, host) = match step_and_record(&claim, *region, true) {
        Some(t) => (t.frame, t.host_ticks),
        None => last_zero(),
    };
    drop(claim);
    Some((frame, host, seed))
}

/// The frame a cycle's sample time names (negative and NaN read as 0).
fn frame_of(sample_time: f64) -> u64 {
    sample_time as u64
}

/// DoIOOperation, in place on `buf`: WriteMix on the output stream copies
/// the mix into the output ring at the cycle's output sample time; ReadInput
/// on the input stream fills the buffer from the input ring at the input
/// sample time, silence where the ring holds nothing. Past the console
/// guard's lease (`lease_holds`) the mix goes nowhere and the input is
/// silence: the user the memory went to has not been seen at the screen
/// for too long. Each call is counted (and each held one); a stale look
/// wakes the ticker (`nudge_ticker`).
///
/// # Safety
/// `cycle` is null or a valid cycle info; `buf` is null or holds `frames`
/// interleaved frames at the stream's channel count.
pub unsafe fn do_io(stream: u32, op: u32, frames: u32, cycle: *const CycleInfo, buf: *mut c_void) {
    if cycle.is_null() || buf.is_null() {
        return;
    }
    let frames = frames as usize;
    let now = host_now();
    let holds = now < LEASE_UNTIL.load(Ordering::Acquire);
    nudge_ticker(now);
    match (op, stream) {
        (OP_WRITE_MIX, STREAM_OUT) => {
            IO_CALLS.fetch_add(1, Ordering::Relaxed);
            if !holds {
                IO_HELD.fetch_add(1, Ordering::Relaxed);
                return;
            }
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
            IO_CALLS.fetch_add(1, Ordering::Relaxed);
            if !holds {
                IO_HELD.fetch_add(1, Ordering::Relaxed);
                out.fill(0.0);
                return;
            }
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
