// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Output from real-time threads with no I/O on them.
//!
//! A real-time thread (MMCSS "Pro Audio", a WASAPI packet loop, the card
//! owner's copy loop) must not write to a console, a pipe or a file: the
//! write can block for longer than the stream's buffer. On the bench a
//! status line written to a file opened with `FILE_WRITE_THROUGH` (as
//! PowerShell's `Start-Process -RedirectStandardOutput` opens it) took up
//! to hundreds of milliseconds, and the thread that wrote it lost a buffer.
//!
//! So a real-time thread pushes a small `Copy` event into a bounded
//! single-producer single-consumer ring (wait-free, no allocation, no lock)
//! and a logger thread at normal priority formats and writes it. When the
//! ring is full the event is dropped and counted, never waited for.
//!
//! Every line the tools print goes through [`line`] (the `outln!` macro),
//! to stdout or, with `--log FILE`, to that file, opened with ordinary
//! cached writes.
//!
//! `anyway-wincapture` and `anyway-card-win` each hold a copy of this
//! file (`src/rtlog.rs`) and declare it as `mod rtlog`; the copies are
//! kept byte-identical by `scripts/check-env-alias-copies.sh`.

use std::cell::UnsafeCell;
use std::fmt;
use std::io::{LineWriter, Write};
use std::mem::MaybeUninit;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

struct Ring<T> {
    slots: Box<[UnsafeCell<MaybeUninit<T>>]>,
    /// Events pushed; written by the producer only. Head and tail sit on
    /// cache lines of their own.
    head: CacheLine<AtomicUsize>,
    /// Events popped; written by the consumer only.
    tail: CacheLine<AtomicUsize>,
    dropped: AtomicU64,
}

#[repr(align(64))]
struct CacheLine<T>(T);

impl<T> std::ops::Deref for CacheLine<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0
    }
}

// SAFETY: a slot is written only by the one producer while it is free
// (head - tail < capacity, seen with Acquire on tail), and read only by
// the one consumer after the producer published it (Release on head,
// Acquire in pop). `T: Send` moves values between the two threads.
unsafe impl<T: Send> Sync for Ring<T> {}

/// The real-time side. Not `Clone`: one producer per ring.
pub struct Producer<T> {
    ring: Arc<Ring<T>>,
}

/// The logger side. Not `Clone`: one consumer per ring.
pub struct Consumer<T> {
    ring: Arc<Ring<T>>,
}

/// A ring of `capacity` events.
pub fn channel<T: Copy + Send>(capacity: usize) -> (Producer<T>, Consumer<T>) {
    assert!(capacity > 0, "a ring needs at least one slot");
    let ring = Arc::new(Ring {
        slots: (0..capacity)
            .map(|_| UnsafeCell::new(MaybeUninit::uninit()))
            .collect(),
        head: CacheLine(AtomicUsize::new(0)),
        tail: CacheLine(AtomicUsize::new(0)),
        dropped: AtomicU64::new(0),
    });
    (Producer { ring: ring.clone() }, Consumer { ring })
}

impl<T: Copy + Send> Producer<T> {
    /// Queues `value`. Wait-free: no lock, no allocation, no system call.
    /// Returns false, and counts the event as dropped, when the ring is
    /// full.
    pub fn push(&mut self, value: T) -> bool {
        let r = &*self.ring;
        let head = r.head.load(Ordering::Relaxed);
        let tail = r.tail.load(Ordering::Acquire);
        if head.wrapping_sub(tail) >= r.slots.len() {
            r.dropped.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        // SAFETY: the slot is free (see the Sync impl) and only this
        // producer writes slots.
        unsafe { (*r.slots[head % r.slots.len()].get()).write(value) };
        r.head.store(head.wrapping_add(1), Ordering::Release);
        true
    }
}

impl<T: Copy + Send> Consumer<T> {
    /// The oldest queued event, if any.
    pub fn pop(&mut self) -> Option<T> {
        let r = &*self.ring;
        let tail = r.tail.load(Ordering::Relaxed);
        let head = r.head.load(Ordering::Acquire);
        if head == tail {
            return None;
        }
        // SAFETY: the producer published this slot (Acquire on head) and
        // does not touch it again until tail passes it.
        let value = unsafe { (*r.slots[tail % r.slots.len()].get()).assume_init_read() };
        r.tail.store(tail.wrapping_add(1), Ordering::Release);
        Some(value)
    }

    /// Events dropped because the ring was full.
    pub fn dropped(&self) -> u64 {
        self.ring.dropped.load(Ordering::Relaxed)
    }
}

/// A thread at normal priority that hands every queued event to `show`
/// (which may block: it is not a real-time thread) until `finish`.
pub struct Logger {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<u64>>,
}

/// How often the logger looks at the ring when it is empty.
const POLL: Duration = Duration::from_millis(5);

/// Starts a logger with a ring of `capacity` events. A thread starts at
/// normal priority (Windows does not pass MMCSS or a raised priority on),
/// so start the logger before the caller raises its own priority, or from
/// any thread.
pub fn spawn<T, F>(capacity: usize, mut show: F) -> (Producer<T>, Logger)
where
    T: Copy + Send + 'static,
    F: FnMut(T) + Send + 'static,
{
    let (producer, mut consumer) = channel(capacity);
    let stop = Arc::new(AtomicBool::new(false));
    let thread = {
        let stop = stop.clone();
        std::thread::Builder::new()
            .name("log".into())
            .spawn(move || {
                loop {
                    // Read the flag before draining, so that every event
                    // pushed before `finish` set it is shown.
                    let last = stop.load(Ordering::Acquire);
                    let mut any = false;
                    while let Some(v) = consumer.pop() {
                        show(v);
                        any = true;
                    }
                    if any {
                        flush();
                    }
                    if last {
                        return consumer.dropped();
                    }
                    std::thread::sleep(POLL);
                }
            })
            .expect("spawn the logger thread")
    };
    (
        producer,
        Logger {
            stop,
            thread: Some(thread),
        },
    )
}

/// How long `finish` waits for the logger to write what is queued. A
/// logger blocked on a stalled stdout (a pipe nobody reads) is left behind
/// after this, with a message, rather than hanging the tool at exit.
pub const FINISH_WAIT: Duration = Duration::from_secs(5);

impl Logger {
    /// Shows what is still queued, stops the thread and returns how many
    /// events were dropped; an error if the thread panicked or did not
    /// finish within `wait`.
    pub fn finish_within(mut self, wait: Duration) -> Result<u64, String> {
        self.stop_and_join(wait)
    }

    /// `finish_within(FINISH_WAIT)`.
    pub fn finish(self) -> Result<u64, String> {
        self.finish_within(FINISH_WAIT)
    }

    fn stop_and_join(&mut self, wait: Duration) -> Result<u64, String> {
        self.stop.store(true, Ordering::Release);
        let Some(thread) = self.thread.take() else {
            return Ok(0);
        };
        let deadline = std::time::Instant::now() + wait;
        while !thread.is_finished() {
            if std::time::Instant::now() >= deadline {
                // Detached: the process may exit with it still blocked,
                // perhaps holding the log file's lock or stdout's: from
                // now on `line` must not wait for either.
                LOGGER_STUCK.store(true, Ordering::Release);
                return Err(format!(
                    "the logger thread did not finish within {:.1} s (output stalled?); lines still queued are lost",
                    wait.as_secs_f64()
                ));
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        thread
            .join()
            .map_err(|_| "the logger thread died (panic); lines after that were lost".to_string())
    }
}

impl Drop for Logger {
    fn drop(&mut self) {
        if let Err(e) = self.stop_and_join(FINISH_WAIT) {
            eprintln!("log: {e}");
        }
    }
}

/// `--log FILE`: where [`line`] writes instead of stdout.
static LOG_FILE: Mutex<Option<LineWriter<std::fs::File>>> = Mutex::new(None);

/// Sends every later [`line`] to `path` (created or truncated), with
/// ordinary cached writes: `File::create` asks for no write-through.
pub fn set_log_file(path: &std::path::Path) -> Result<(), String> {
    let file = std::fs::File::create(path).map_err(|e| format!("{}: {e}", path.display()))?;
    *LOG_FILE.lock().unwrap_or_else(|e| e.into_inner()) = Some(LineWriter::new(file));
    Ok(())
}

/// Writes one line to the log file, or to stdout. Not for real-time
/// threads (it may block); they queue an event instead.
pub fn line(args: fmt::Arguments<'_>) {
    if LOGGER_STUCK.load(Ordering::Acquire) {
        return line_without_waiting(args);
    }
    let mut file = LOG_FILE.lock().unwrap_or_else(|e| e.into_inner());
    let written = match file.as_mut() {
        Some(f) => writeln!(f, "{args}"),
        None => writeln!(std::io::stdout().lock(), "{args}"),
    };
    if let Err(e) = written {
        write_failed("output", &e);
    }
}

/// Set when a logger thread was left behind blocked (see `stop_and_join`).
static LOGGER_STUCK: AtomicBool = AtomicBool::new(false);

/// `line` once a logger is stuck: the log file only if its lock is free
/// at once, else stderr (stdout may be what the logger is stuck on).
fn line_without_waiting(args: fmt::Arguments<'_>) {
    if let Some(mut file) = match LOG_FILE.try_lock() {
        Ok(g) => Some(g),
        Err(std::sync::TryLockError::Poisoned(p)) => Some(p.into_inner()),
        Err(std::sync::TryLockError::WouldBlock) => None,
    } {
        if let Some(f) = file.as_mut() {
            if writeln!(f, "{args}").is_ok() {
                return;
            }
        }
    }
    eprintln!("{args}");
}

static WRITE_FAILED: AtomicBool = AtomicBool::new(false);

/// Says once, on stderr, that output was lost (a full disk, a closed
/// pipe), so that a log that stops early does not look complete.
pub fn write_failed(what: &str, e: &std::io::Error) {
    if !WRITE_FAILED.swap(true, Ordering::Relaxed) {
        eprintln!("log: writing the {what} failed ({e}); later lines may be missing");
    }
}

/// Flushes stdout (the log file is line-buffered already).
pub fn flush() {
    let _ = std::io::stdout().lock().flush();
}

/// `println!` through [`line`]. (Declare the module `#[macro_use]`, before
/// the modules that use it.) Off Windows `anyway-card-win` has no user.
#[allow(unused_macros)]
macro_rules! outln {
    ($($t:tt)*) => {
        $crate::rtlog::line(format_args!($($t)*))
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_come_out_in_order() {
        let (mut p, mut c) = channel::<u32>(4);
        assert!(p.push(1) && p.push(2) && p.push(3));
        assert_eq!(c.pop(), Some(1));
        assert!(p.push(4) && p.push(5));
        assert_eq!(
            std::iter::from_fn(|| c.pop()).collect::<Vec<_>>(),
            vec![2, 3, 4, 5]
        );
        assert_eq!(c.pop(), None);
        assert_eq!(c.dropped(), 0);
    }

    #[test]
    fn a_full_ring_drops_and_counts_and_never_waits() {
        let (mut p, mut c) = channel::<u8>(2);
        assert!(p.push(1) && p.push(2));
        assert!(!p.push(3));
        assert!(!p.push(4));
        assert_eq!(c.dropped(), 2);
        assert_eq!(c.pop(), Some(1));
        assert!(p.push(5));
        assert_eq!((c.pop(), c.pop(), c.pop()), (Some(2), Some(5), None));
    }

    #[test]
    fn a_stalled_logger_is_left_behind_with_a_message() {
        let release = Arc::new(AtomicBool::new(false));
        let (mut p, logger) = {
            let release = release.clone();
            spawn(4, move |_: u8| {
                while !release.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(1));
                }
            })
        };
        assert!(p.push(1));
        let e = logger
            .finish_within(Duration::from_millis(100))
            .expect_err("the logger is stuck in show");
        assert!(e.contains("did not finish within 0.1 s"), "{e}");
        release.store(true, Ordering::Relaxed);
    }

    /// Once a logger is stuck (holding the log file's lock), `line` goes to
    /// stderr instead of waiting for the lock.
    #[test]
    fn output_after_a_stuck_logger_does_not_wait() {
        LOGGER_STUCK.store(true, Ordering::Release);
        let held = LOG_FILE.lock().unwrap_or_else(|e| e.into_inner());
        let writer = std::thread::spawn(|| line(format_args!("summary line (test)")));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !writer.is_finished() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(writer.is_finished(), "line() waited for the held lock");
        drop(held);
        writer.join().unwrap();
    }

    #[test]
    fn a_logger_that_panicked_is_reported() {
        let (mut p, logger) = spawn(4, |_: u8| panic!("show failed"));
        assert!(p.push(1));
        let e = logger.finish().expect_err("the logger panicked");
        assert!(e.contains("died"), "{e}");
    }

    #[test]
    fn wraps_many_times() {
        let (mut p, mut c) = channel::<u64>(3);
        for i in 0..10_000u64 {
            assert!(p.push(i));
            if i % 2 == 1 {
                assert_eq!(c.pop(), Some(i - 1));
                assert_eq!(c.pop(), Some(i));
            }
        }
        assert_eq!(c.pop(), None);
    }

    #[test]
    fn two_threads_lose_nothing_that_was_accepted() {
        let (mut p, mut c) = channel::<u64>(64);
        let producer = std::thread::spawn(move || {
            let mut accepted = Vec::new();
            for i in 0..200_000u64 {
                if p.push(i) {
                    accepted.push(i);
                }
            }
            accepted
        });
        let mut got = Vec::new();
        loop {
            match c.pop() {
                Some(v) => got.push(v),
                None if producer.is_finished() => {
                    // Whatever is left after the producer ended.
                    got.extend(std::iter::from_fn(|| c.pop()));
                    break;
                }
                None => std::thread::yield_now(),
            }
        }
        let accepted = producer.join().unwrap();
        assert_eq!(got, accepted);
        assert_eq!(c.dropped(), 200_000 - accepted.len() as u64);
    }

    #[test]
    fn the_logger_shows_everything_queued_before_finish() {
        let seen = Arc::new(AtomicU64::new(0));
        let sum = Arc::new(AtomicU64::new(0));
        let (mut p, logger) = {
            let (seen, sum) = (seen.clone(), sum.clone());
            spawn(1024, move |v: u64| {
                seen.fetch_add(1, Ordering::Relaxed);
                sum.fetch_add(v, Ordering::Relaxed);
            })
        };
        for i in 1..=1000u64 {
            assert!(p.push(i));
        }
        assert_eq!(logger.finish(), Ok(0));
        assert_eq!(seen.load(Ordering::Relaxed), 1000);
        assert_eq!(sum.load(Ordering::Relaxed), 500_500);
    }
}
