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
//! memory (see `docs/design/card-access.md`). That takes a lock and,
//! while the memory's name is out, asks configd who is at the screen at
//! every wake: a system call and a message, never on the audio thread. A
//! look that finds the same user renews the audio path's lease. A `pdAc`
//! request that saw a change wakes it early.
//!
//! The thread runs at the user-initiated QoS class, so the system does not
//! let its timer slip as it may for a background thread; a wake that comes
//! more than [`LATE_WAKE`] after the one before (and later than it was
//! asked for) is logged, so throttling shows in the log.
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
use std::time::{Duration, Instant};

/// The usual wait between wakes: a quarter of a zero period.
const WAKE: Duration =
    Duration::from_nanos(ZERO_PERIOD as u64 * 1_000_000_000 / 4 / SAMPLE_RATE as u64);
/// The shortest wait a test may ask for, so even then it does not spin.
#[cfg(feature = "test-hooks")]
const SHORTEST_WAKE: Duration = Duration::from_micros(50);
/// A test's wait between wakes in nanoseconds; u64::MAX for the usual one.
#[cfg(feature = "test-hooks")]
static TEST_WAKE_NS: AtomicU64 = AtomicU64::new(u64::MAX);
/// A test's request: every start fails as a refused spawn would, until `allow_spawn`.
#[cfg(feature = "test-hooks")]
static TEST_REFUSE_SPAWN: AtomicBool = AtomicBool::new(false);
/// A test's request: the running ticker panics at its next wake.
#[cfg(feature = "test-hooks")]
static TEST_PANIC: AtomicBool = AtomicBool::new(false);
/// Ticker threads started and not yet ended.
static RUNNING: AtomicU32 = AtomicU32::new(0);
/// A gap between wakes longer than this (and than the wait asked for) is logged.
pub const LATE_WAKE: Duration = Duration::from_millis(500);

struct Ticker {
    thread: JoinHandle<()>,
    stop: Arc<AtomicBool>,
}

/// The running ticker. Taken by Initialize and the reset (start and stop),
/// and briefly by `wake_now`, from a pdAc request and from configd's
/// notification. Nothing holds it while taking another lock: `stop` lets go
/// of it before the join.
static TICKER: Mutex<Option<Ticker>> = Mutex::new(None);

/// Starts the ticker, unless it runs already. One that ended (a panic)
/// is replaced: its handle is let go without a join, since this may be
/// called from that very thread as it ends.
pub fn start() -> std::io::Result<()> {
    let mut ticker = TICKER.lock().unwrap_or_else(|e| e.into_inner());
    if ticker.is_some() && alive() {
        return Ok(());
    }
    drop(ticker.take());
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
    if TEST_REFUSE_SPAWN.load(Ordering::Relaxed) {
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
    /// card's status that the clock now moves only during IO, and starts
    /// the ticker again (`revive`). Until a look succeeds again the
    /// audio path stays held by the lease: the card fails closed.
    struct Ended<'a>(&'a AtomicBool);
    impl Drop for Ended<'_> {
        fn drop(&mut self) {
            let panicked = std::thread::panicking();
            if panicked {
                crate::state::set_ticker_note(&format!("{IO_ONLY}: the ticker thread stopped"));
            }
            RUNNING.fetch_sub(1, Ordering::Relaxed);
            if panicked && !self.0.load(Ordering::Acquire) {
                revive("the ticker thread stopped");
            }
        }
    }
    let _ended = Ended(stop);
    raise_qos();
    let mut last = Instant::now();
    while !stop.load(Ordering::Acquire) {
        #[cfg(feature = "test-hooks")]
        if TEST_PANIC.swap(false, Ordering::Relaxed) {
            panic!("a ticker panic for a test");
        }
        io::tick();
        // Not part of the clock's step: system calls, and a lock.
        crate::state::check_console();
        let asked = wake();
        std::thread::park_timeout(asked);
        let now = Instant::now();
        let gap = now.saturating_duration_since(last);
        last = now;
        if gap > LATE_WAKE && gap > asked {
            crate::access::log(&format!(
                "the ticker woke {} ms after its last wake (asked for {} ms)",
                gap.as_millis(),
                asked.as_millis()
            ));
        }
    }
}

/// Puts this thread in the user-initiated QoS class; says so in the log if
/// the system refuses.
fn raise_qos() {
    // SAFETY: sets this thread's own class; no pointers.
    let r = unsafe {
        libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_USER_INITIATED, 0)
    };
    if r != 0 {
        crate::access::log(&format!(
            "the ticker could not take the user-initiated QoS class (error {r})"
        ));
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

/// Shortest time between two attempts of `revive`.
const REVIVE_EVERY: Duration = Duration::from_secs(1);
/// When `revive` last tried to start the ticker.
static LAST_REVIVE: Mutex<Option<Instant>> = Mutex::new(None);

/// With no ticker running (it could not start, or it died): starts it
/// again, at most one attempt a second, and logs the outcome after `why`.
/// Called when the ticker ends on a panic, at each `pdAc` request and at
/// each notification from configd.
pub fn revive(why: &str) {
    if alive() {
        return;
    }
    {
        let mut last = LAST_REVIVE.lock().unwrap_or_else(|e| e.into_inner());
        if last.is_some_and(|t| t.elapsed() < REVIVE_EVERY) {
            return;
        }
        *last = Some(Instant::now());
    }
    match start() {
        Ok(()) => {
            crate::state::set_ticker_note("");
            crate::access::log(&format!("{why}; started the ticker thread again"));
        }
        Err(e) => crate::access::log(&format!(
            "{why}; could not start the ticker thread again: {e}; the card is silent until a look confirms the user at the screen"
        )),
    }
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
    *LAST_REVIVE.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// Sets the wait between wakes (None: the usual quarter period).
#[cfg(feature = "test-hooks")]
pub fn set_test_wake(wake: Option<Duration>) {
    let ns = wake.map_or(u64::MAX, |w| {
        u64::try_from(w.as_nanos()).unwrap_or(u64::MAX - 1)
    });
    TEST_WAKE_NS.store(ns, Ordering::Relaxed);
}

/// Makes every start fail as a refused spawn would, until `allow_spawn`.
#[cfg(feature = "test-hooks")]
pub fn refuse_next_spawn() {
    TEST_REFUSE_SPAWN.store(true, Ordering::Relaxed);
}

/// Lets starts succeed again after `refuse_next_spawn`.
#[cfg(feature = "test-hooks")]
pub fn allow_spawn() {
    TEST_REFUSE_SPAWN.store(false, Ordering::Relaxed);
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
