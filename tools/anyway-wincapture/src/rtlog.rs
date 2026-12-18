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
//! This file is shared by `anyway-wincapture` and `anyway-card-win`
//! (`#[path]`); both declare it as `mod rtlog`.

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
    /// Events pushed; written by the producer only.
    head: AtomicUsize,
    /// Events popped; written by the consumer only.
    tail: AtomicUsize,
    dropped: AtomicU64,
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
        head: AtomicUsize::new(0),
        tail: AtomicUsize::new(0),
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

impl Logger {
    /// Shows what is still queued, stops the thread and returns how many
    /// events were dropped.
    pub fn finish(mut self) -> u64 {
        self.stop_and_join()
    }

    fn stop_and_join(&mut self) -> u64 {
        self.stop.store(true, Ordering::Release);
        self.thread
            .take()
            .map_or(0, |t| t.join().unwrap_or_default())
    }
}

impl Drop for Logger {
    fn drop(&mut self) {
        self.stop_and_join();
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
    let mut file = LOG_FILE.lock().unwrap_or_else(|e| e.into_inner());
    match file.as_mut() {
        Some(f) => {
            let _ = writeln!(f, "{args}");
        }
        None => {
            let _ = writeln!(std::io::stdout().lock(), "{args}");
        }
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
    use std::sync::atomic::AtomicU64;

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
        assert_eq!(logger.finish(), 0);
        assert_eq!(seen.load(Ordering::Relaxed), 1000);
        assert_eq!(sum.load(Ordering::Relaxed), 500_500);
    }
}
