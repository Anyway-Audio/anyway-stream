// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The ticker: a plain thread, started at Initialize, that steps the card's
//! clock while no program runs IO, so the card time, the rate following
//! the owner's target and the return home behave as they do during IO.
//!
//! It wakes every quarter of a zero period (85 ms) and calls `io::tick`,
//! which gives way while IO runs and never waits for the clock (see
//! "Who steps the clock" in `io.rs`). Its work at each wake is a few
//! atomic loads, and once a period one step of the clock: microseconds.
//! Nothing it reads from the shared memory can make it loop: the clock's
//! step is bounded however the target is set, and the wait between wakes
//! is its own.
//!
//! After the clock's step, each wake also handles a change of the user at
//! the Mac's screen (`state::check_console`), which may rotate the card's
//! memory (see `docs/design/card-access.md`). That takes a lock and, when
//! configd said the console changed (or once in 24 wakes), asks configd
//! who is at the screen: a system call and a message, never on the audio
//! thread. configd's notification and a `pdAc` request wake it early.
//!
//! The thread lives until `stop` (the reset), which joins it before the
//! region is let go. Only the tests reset: the plug-in has no teardown
//! entry (its Release does nothing and the region is never let go), so in
//! Core Audio's helper the thread lives as long as the process.
use crate::io;
use anyway_card_layout::{SAMPLE_RATE, ZERO_PERIOD};
#[cfg(feature = "test-hooks")]
use std::sync::atomic::AtomicU64;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

/// The usual wait between wakes: a quarter of a zero period.
const WAKE: Duration =
    Duration::from_nanos(ZERO_PERIOD as u64 * 1_000_000_000 / 4 / SAMPLE_RATE as u64);
/// The shortest wait a test may ask for, so even then it does not spin.
#[cfg(feature = "test-hooks")]
const SHORTEST_WAKE: Duration = Duration::from_micros(50);
/// A test's wait between wakes in nanoseconds; u64::MAX for the usual one.
#[cfg(feature = "test-hooks")]
static TEST_WAKE_NS: AtomicU64 = AtomicU64::new(u64::MAX);
/// A test's request: the next start fails as a refused spawn would.
#[cfg(feature = "test-hooks")]
static TEST_REFUSE_SPAWN: AtomicBool = AtomicBool::new(false);
/// A test's request: the running ticker panics at its next wake.
#[cfg(feature = "test-hooks")]
static TEST_PANIC: AtomicBool = AtomicBool::new(false);
/// Ticker threads started and not yet ended.
static RUNNING: AtomicU32 = AtomicU32::new(0);

struct Ticker {
    thread: JoinHandle<()>,
    stop: Arc<AtomicBool>,
}

/// The running ticker. Taken by Initialize and the reset (start and stop),
/// and briefly by `wake_now`, from a pdAc request and from configd's
/// notification. Nothing holds it while taking another lock: `stop` lets go
/// of it before the join.
static TICKER: Mutex<Option<Ticker>> = Mutex::new(None);

/// Starts the ticker, unless it runs already.
pub fn start() -> std::io::Result<()> {
    let mut ticker = TICKER.lock().unwrap_or_else(|e| e.into_inner());
    if ticker.is_some() {
        return Ok(());
    }
    let stop = Arc::new(AtomicBool::new(false));
    let told = Arc::clone(&stop);
    RUNNING.fetch_add(1, Ordering::Relaxed);
    let spawned = spawn(move || run(&told));
    match spawned {
        Ok(thread) => {
            *ticker = Some(Ticker { thread, stop });
            Ok(())
        }
        Err(e) => {
            RUNNING.fetch_sub(1, Ordering::Relaxed);
            Err(e)
        }
    }
}

fn spawn(f: impl FnOnce() + Send + 'static) -> std::io::Result<JoinHandle<()>> {
    #[cfg(feature = "test-hooks")]
    if TEST_REFUSE_SPAWN.swap(false, Ordering::Relaxed) {
        return Err(std::io::Error::other("refused for a test"));
    }
    std::thread::Builder::new()
        .name("anyway-card-clock".into())
        .spawn(f)
}

/// What the card's status gains when the ticker cannot run.
pub const IO_ONLY: &str = "the clock moves only during IO";

fn run(stop: &AtomicBool) {
    /// Counts the thread out however it ends; on a panic, says in the
    /// card's status that the clock now moves only during IO.
    struct Ended;
    impl Drop for Ended {
        fn drop(&mut self) {
            if std::thread::panicking() {
                crate::state::add_status(&format!("{IO_ONLY}: the ticker thread stopped"));
            }
            RUNNING.fetch_sub(1, Ordering::Relaxed);
        }
    }
    let _ended = Ended;
    while !stop.load(Ordering::Acquire) {
        #[cfg(feature = "test-hooks")]
        if TEST_PANIC.swap(false, Ordering::Relaxed) {
            panic!("a ticker panic for a test");
        }
        io::tick();
        // Not part of the clock's step: system calls, and a lock.
        crate::state::check_console();
        std::thread::park_timeout(wake());
    }
}

#[cfg(feature = "test-hooks")]
fn wake() -> Duration {
    match TEST_WAKE_NS.load(Ordering::Relaxed) {
        u64::MAX => WAKE,
        ns => Duration::from_nanos(ns).max(SHORTEST_WAKE),
    }
}

#[cfg(not(feature = "test-hooks"))]
fn wake() -> Duration {
    WAKE
}

/// Wakes the ticker now, if it runs (a console change to act on).
pub fn wake_now() {
    if let Some(t) = TICKER.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        t.thread.thread().unpark();
    }
}

/// True while a ticker thread runs.
pub fn alive() -> bool {
    RUNNING.load(Ordering::Relaxed) > 0
}

/// Stops the ticker and waits for its thread to end.
pub fn stop() {
    let ticker = TICKER.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(t) = ticker {
        t.stop.store(true, Ordering::Release);
        t.thread.thread().unpark();
        // A ticker that panicked has ended all the same.
        let _ = t.thread.join();
    }
}

/// Sets the wait between wakes (None: the usual quarter period).
#[cfg(feature = "test-hooks")]
pub fn set_test_wake(wake: Option<Duration>) {
    let ns = wake.map_or(u64::MAX, |w| {
        u64::try_from(w.as_nanos()).unwrap_or(u64::MAX - 1)
    });
    TEST_WAKE_NS.store(ns, Ordering::Relaxed);
}

/// Makes the next start fail as a refused spawn would.
#[cfg(feature = "test-hooks")]
pub fn refuse_next_spawn() {
    TEST_REFUSE_SPAWN.store(true, Ordering::Relaxed);
}

/// Makes the running ticker panic at its next wake.
#[cfg(feature = "test-hooks")]
pub fn panic_at_next_wake() {
    TEST_PANIC.store(true, Ordering::Relaxed);
}

/// Ticker threads running.
#[cfg(feature = "test-hooks")]
pub fn running() -> u32 {
    RUNNING.load(Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_usual_wake_is_a_quarter_period() {
        assert_eq!(WAKE, Duration::from_nanos(85_333_333));
    }
}
