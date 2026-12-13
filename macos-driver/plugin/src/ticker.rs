// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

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
//! The thread lives until `stop` (the reset), which joins it before the
//! region is let go. Only the tests reset: the plug-in has no teardown
//! entry (its Release does nothing and the region is never let go), so in
//! Core Audio's helper the thread lives as long as the process.
use crate::io;
use paradiso_card_layout::{SAMPLE_RATE, ZERO_PERIOD};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

/// The usual wait between wakes: a quarter of a zero period.
const WAKE: Duration = Duration::from_nanos(ZERO_PERIOD as u64 * 1_000_000_000 / 4 / SAMPLE_RATE as u64);
/// The shortest wait a test may ask for, so even then it does not spin.
const SHORTEST_WAKE: Duration = Duration::from_micros(50);
/// A test's wait between wakes in nanoseconds; u64::MAX for the usual one.
static TEST_WAKE_NS: AtomicU64 = AtomicU64::new(u64::MAX);
/// Ticker threads started and not yet ended.
static RUNNING: AtomicU32 = AtomicU32::new(0);

struct Ticker {
    thread: JoinHandle<()>,
    stop: Arc<AtomicBool>,
}

/// The running ticker. Only Initialize and the reset take this lock.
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
    let spawned = std::thread::Builder::new()
        .name("paradiso-card-clock".into())
        .spawn(move || run(&told));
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

fn run(stop: &AtomicBool) {
    /// Counts the thread out however it ends (a panic too).
    struct Ended;
    impl Drop for Ended {
        fn drop(&mut self) {
            RUNNING.fetch_sub(1, Ordering::Relaxed);
        }
    }
    let _ended = Ended;
    while !stop.load(Ordering::Acquire) {
        io::tick();
        std::thread::park_timeout(wake());
    }
}

fn wake() -> Duration {
    match TEST_WAKE_NS.load(Ordering::Relaxed) {
        u64::MAX => WAKE,
        ns => Duration::from_nanos(ns).max(SHORTEST_WAKE),
    }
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
pub fn set_test_wake(wake: Option<Duration>) {
    let ns = wake.map_or(u64::MAX, |w| u64::try_from(w.as_nanos()).unwrap_or(u64::MAX - 1));
    TEST_WAKE_NS.store(ns, Ordering::Relaxed);
}

/// Ticker threads running.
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
