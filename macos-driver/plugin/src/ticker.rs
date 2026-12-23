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
//! The thread runs at the user-initiated QoS class and is woken by a
//! dispatch timer made with `DISPATCH_TIMER_STRICT` (no leeway, not
//! coalesced) on a queue of the user-interactive class, through a
//! semaphore it waits on (with a timeout of its own as a fallback). The
//! owner's retime on macOS 27.3 saw wakes 0.5 to 4.3 s apart with only
//! the QoS class and a timed park. A wait that lasts more than
//! [`LATE_WAKE`] (and longer than was asked for) is logged, so throttling
//! shows in the log; a look that takes more than [`SLOW_LOOK`] (configd
//! slow to answer) is logged apart. After each wait the semaphore is
//! drained, so signals that piled up during a slow look give one look.
//! StartIO signals the semaphore too (`signal`): it never waits.
//!
//! The thread lives until `stop` (the reset), which joins it before the
//! region is let go. Only the tests reset: the plug-in has no teardown
//! entry (its Release does nothing and the region is never let go), so in
//! Core Audio's helper the thread lives as long as the process.
use crate::io;
use anyway_card_layout::{SAMPLE_RATE, ZERO_PERIOD};
use std::ffi::c_void;
#[cfg(feature = "test-hooks")]
use std::sync::atomic::AtomicU64;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, Ordering};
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
/// A wait longer than this (and than the wait asked for) is logged.
pub const LATE_WAKE: Duration = Duration::from_millis(500);
/// A look at the console (the ticker's check) longer than this is logged.
pub const SLOW_LOOK: Duration = Duration::from_millis(100);

// libdispatch (in libSystem): a semaphore the ticker waits on, and a
// strict timer that signals it.
extern "C" {
    fn dispatch_semaphore_create(value: isize) -> *mut c_void;
    fn dispatch_semaphore_signal(sem: *mut c_void) -> isize;
    fn dispatch_semaphore_wait(sem: *mut c_void, timeout: u64) -> isize;
    fn dispatch_time(when: u64, delta: i64) -> u64;
    fn dispatch_queue_attr_make_with_qos_class(
        attr: *mut c_void,
        qos: libc::qos_class_t,
        relative: libc::c_int,
    ) -> *mut c_void;
    fn dispatch_queue_create(label: *const libc::c_char, attr: *const c_void) -> *mut c_void;
    fn dispatch_source_create(
        kind: *const c_void,
        handle: usize,
        mask: usize,
        queue: *mut c_void,
    ) -> *mut c_void;
    fn dispatch_source_set_timer(source: *mut c_void, start: u64, interval: u64, leeway: u64);
    fn dispatch_source_set_event_handler_f(
        source: *mut c_void,
        handler: extern "C" fn(*mut c_void),
    );
    fn dispatch_resume(object: *mut c_void);
    static _dispatch_source_type_timer: c_void;
}
/// `DISPATCH_TIMER_STRICT`: the system does not coalesce or defer this timer.
const DISPATCH_TIMER_STRICT: usize = 0x1;
const DISPATCH_TIME_NOW: u64 = 0;
const DISPATCH_TIME_FOREVER: u64 = u64::MAX;

/// What wakes the ticker: a semaphore (signalled by the strict timer, by
/// `wake_now` and by `stop`), and the strict timer. Made once and kept
/// for the life of the process; the timer is stopped while no ticker runs.
struct Waker {
    sem: AtomicPtr<c_void>,
    timer: AtomicPtr<c_void>,
}
static WAKER: Waker = Waker {
    sem: AtomicPtr::new(std::ptr::null_mut()),
    timer: AtomicPtr::new(std::ptr::null_mut()),
};
static WAKER_ONCE: std::sync::Once = std::sync::Once::new();

extern "C" fn timer_fired(_context: *mut c_void) {
    signal();
}

/// Makes the semaphore and the strict timer (on a serial queue of the
/// user-interactive QoS class), once. A part that cannot be made stays
/// null: without the timer the ticker waits on the semaphore with its own
/// timeout, as before.
fn make_waker() {
    WAKER_ONCE.call_once(|| unsafe {
        let sem = dispatch_semaphore_create(0);
        WAKER.sem.store(sem, Ordering::Release);
        let attr = dispatch_queue_attr_make_with_qos_class(
            std::ptr::null_mut(),
            libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE,
            0,
        );
        let queue = dispatch_queue_create(c"audio.anyway.card.ticker".as_ptr(), attr.cast_const());
        if sem.is_null() || queue.is_null() {
            crate::access::log(
                "the ticker's strict timer could not be made; it keeps its own time",
            );
            return;
        }
        let timer = dispatch_source_create(
            &_dispatch_source_type_timer,
            0,
            DISPATCH_TIMER_STRICT,
            queue,
        );
        if timer.is_null() {
            crate::access::log(
                "the ticker's strict timer could not be made; it keeps its own time",
            );
            return;
        }
        dispatch_source_set_event_handler_f(timer, timer_fired);
        dispatch_source_set_timer(timer, DISPATCH_TIME_FOREVER, 0, 0);
        dispatch_resume(timer);
        WAKER.timer.store(timer, Ordering::Release);
    });
}

/// Signals the ticker's semaphore (if made): asks for a wake now. No lock:
/// safe from StartIO.
pub fn signal() {
    let sem = WAKER.sem.load(Ordering::Acquire);
    if !sem.is_null() {
        // SAFETY: a semaphore made by make_waker, never released.
        unsafe { dispatch_semaphore_signal(sem) };
    }
}

fn nanos(d: Duration) -> u64 {
    u64::try_from(d.as_nanos()).unwrap_or(u64::MAX / 2)
}

/// Fires the strict timer every `every` from now, with no leeway (None:
/// stopped). False if there is no timer.
fn arm(every: Option<Duration>) -> bool {
    let timer = WAKER.timer.load(Ordering::Acquire);
    if timer.is_null() {
        return false;
    }
    #[cfg(feature = "test-hooks")]
    if every.is_some() && TEST_DEAD_TIMER.load(Ordering::Relaxed) {
        return true;
    }
    // SAFETY: a timer source made by make_waker, never released.
    unsafe {
        match every {
            Some(d) => {
                let ns = nanos(d);
                let start = dispatch_time(DISPATCH_TIME_NOW, i64::try_from(ns).unwrap_or(i64::MAX));
                dispatch_source_set_timer(timer, start, ns, 0);
            }
            None => dispatch_source_set_timer(timer, DISPATCH_TIME_FOREVER, 0, 0),
        }
    }
    true
}

/// Waits on the semaphore for at most `limit`. True if the wait ran out
/// (nothing signalled: not the timer, not a request).
fn wait_for(limit: Duration) -> bool {
    let sem = WAKER.sem.load(Ordering::Acquire);
    if sem.is_null() {
        std::thread::park_timeout(limit);
        return false;
    }
    let ns = i64::try_from(nanos(limit)).unwrap_or(i64::MAX);
    // SAFETY: as in signal.
    unsafe {
        let ran_out = dispatch_semaphore_wait(sem, dispatch_time(DISPATCH_TIME_NOW, ns)) != 0;
        // Signals that piled up meanwhile (during a slow look, say) ask for
        // one look, not one each: take them all now.
        while dispatch_semaphore_wait(sem, DISPATCH_TIME_NOW) == 0 {}
        ran_out
    }
}

/// At most one line a second about the fallback waking the ticker: when
/// the last went out, and how many were left out since.
static FALLBACK_LOG: Mutex<(Option<Instant>, u32)> = Mutex::new((None, 0));

/// Logs that the fallback, not the strict timer, woke the ticker after
/// `waited`; at most one line a second, the next saying how many were left out.
fn log_fallback(waited: Duration) {
    let mut log = FALLBACK_LOG.lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    if log
        .0
        .is_some_and(|t| now.saturating_duration_since(t) < Duration::from_secs(1))
    {
        log.1 = log.1.saturating_add(1);
        return;
    }
    let more = std::mem::take(&mut log.1);
    log.0 = Some(now);
    drop(log);
    let mut text = format!(
        "the strict timer did not wake the ticker; its own wait did, after {} ms",
        waited.as_millis()
    );
    if more > 0 {
        text.push_str(&format!(" (and {more} more times since the last line)"));
    }
    crate::access::log(&text);
}

/// A test's request: arming the strict timer does nothing (a dead timer).
#[cfg(feature = "test-hooks")]
static TEST_DEAD_TIMER: AtomicBool = AtomicBool::new(false);

/// Makes the strict timer dead (it is never armed) or alive again.
#[cfg(feature = "test-hooks")]
pub fn set_dead_timer(dead: bool) {
    TEST_DEAD_TIMER.store(dead, Ordering::Relaxed);
}

/// A test's request: the ticker runs but neither steps nor looks (stalled).
#[cfg(feature = "test-hooks")]
static TEST_STALL: AtomicBool = AtomicBool::new(false);

/// Stalls the ticker (alive, but no step and no look) or lets it go on.
#[cfg(feature = "test-hooks")]
pub fn set_stalled(stalled: bool) {
    TEST_STALL.store(stalled, Ordering::Relaxed);
}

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
            // The timer first: once RUNNING drops, a replacement ticker may
            // start and arm it, and this thread must not stop it after that.
            arm(None);
            RUNNING.fetch_sub(1, Ordering::Relaxed);
            if panicked && !self.0.load(Ordering::Acquire) {
                revive("the ticker thread stopped");
            }
        }
    }
    let _ended = Ended(stop);
    raise_qos();
    make_waker();
    let mut armed = None;
    while !stop.load(Ordering::Acquire) {
        #[cfg(feature = "test-hooks")]
        if TEST_PANIC.swap(false, Ordering::Relaxed) {
            panic!("a ticker panic for a test");
        }
        #[cfg(feature = "test-hooks")]
        if TEST_STALL.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(5));
            continue;
        }
        io::tick();
        // Not part of the clock's step: system calls, and a lock.
        let look = Instant::now();
        crate::state::check_console();
        let took = look.elapsed();
        if took > SLOW_LOOK {
            crate::access::log(&format!(
                "the ticker's look at the console took {} ms",
                took.as_millis()
            ));
        }
        let asked = wake();
        // The strict timer wakes the ticker; its own timeout is only a
        // fallback, for when there is no timer or it does not fire.
        let waiting = Instant::now();
        if armed != Some(asked) {
            armed = arm(Some(asked)).then_some(asked);
        }
        let ran_out = wait_for(if armed.is_some() {
            asked.saturating_mul(4)
        } else {
            asked
        });
        if ran_out && armed.is_some() {
            // Four of the timer's periods with no signal: the strict timer
            // did not fire, and only the ticker's own wait woke it (about
            // 341 ms, under the late-wake line above).
            log_fallback(waiting.elapsed());
        }
        // How late the wake itself was: the wait alone, not the look
        // before it (logged apart, above).
        let waited = waiting.elapsed();
        if waited > LATE_WAKE && waited > asked {
            crate::access::log(&format!(
                "the ticker woke {} ms after it began to wait (asked for {} ms)",
                waited.as_millis(),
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
        signal();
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
        signal();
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
