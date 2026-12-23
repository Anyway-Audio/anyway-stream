// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! For tests only, behind the `test-hooks` feature, not a stable interface:
//! tests in real time on a machine that has other work.
//!
//! A test that sends a packet a millisecond and says what must have come
//! 20 ms later is right about the code only while its threads run when they
//! should. Where the machine has other work a thread may wait far longer
//! than that for a processor: up to 55 ms was measured on a build machine
//! at a load of 20 on 14 cores. In 256 runs of the tests of two legs there,
//! 18 failed, each while a thread had waited 14 ms or more, and none of the
//! 172 without such a wait did.
//!
//! So [`judged`] measures, during each run of a test, how long threads
//! waited, and runs a test again that failed while one waited longer than
//! [`HELD_UP`]. A failure in a run in which none did counts at once. Each
//! run not judged is counted and said on the terminal, also where the test
//! passes in the end: tests that are disturbed everywhere judge nothing, and
//! that must be noticed.
//!
//! A crate whose tests run without that feature holds a byte-identical copy
//! (a file outside its folder is not in the published package);
//! `scripts/check-env-alias-copies.sh` keeps the copies equal.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::OsString;
use std::io::Write;
use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// The wait for a processor from which on a run that fails is not judged.
pub const HELD_UP: Duration = Duration::from_millis(10);
/// How often a test is run that the machine disturbs each time.
pub const RUNS: usize = 8;
/// How long each of the watching threads sleeps at a time.
const NAP: Duration = Duration::from_millis(1);

/// The runs so far in this program, and those of them not judged.
static RUN: AtomicU64 = AtomicU64::new(0);
static NOT_JUDGED: AtomicU64 = AtomicU64::new(0);

thread_local! {
    /// The longest wait of the run that this thread is running.
    static CURRENT: RefCell<Option<Longest>> = const { RefCell::new(None) };
}

/// The longest wait seen, in µs.
#[derive(Clone, Default)]
struct Longest(Arc<AtomicU64>);

impl Longest {
    fn saw(&self, wait: Duration) {
        let us = u64::try_from(wait.as_micros()).unwrap_or(u64::MAX);
        self.0.fetch_max(us, Ordering::Relaxed);
    }

    fn get(&self) -> Duration {
        Duration::from_micros(self.0.load(Ordering::Relaxed))
    }
}

/// The test itself was `late` for what it does at a set time: counts as a
/// wait of the run on this thread, if there is one.
pub fn late_by(late: Duration) {
    CURRENT.with_borrow(|longest| {
        if let Some(longest) = longest {
            longest.saw(late);
        }
    });
}

/// Runs `test`, and again if it fails while the machine held a thread up:
/// see the module's notes.
pub fn judged(test: impl Fn()) {
    judge(&test, &|run, wait| {
        let runs = RUN.fetch_add(1, Ordering::Relaxed) + 1;
        let not_judged = NOT_JUDGED.fetch_add(1, Ordering::Relaxed) + 1;
        let thread = std::thread::current();
        // Not by `eprintln`, which cargo keeps back where the test passes.
        let _ = writeln!(
            std::io::stderr(),
            "NOT JUDGED: {} run {run}: a thread waited {wait:?} for a processor; \
             {not_judged} of {runs} runs in this program so far",
            thread.name().unwrap_or("a test"),
        );
    });
    RUN.fetch_add(1, Ordering::Relaxed);
}

/// Runs `test` once, and says also how long a thread waited for a processor
/// at most while it ran: [`judged`]'s measure, for a test that is not run
/// again and has to say why it failed.
pub fn longest_wait<T>(test: impl FnOnce() -> T) -> (T, Duration) {
    let longest = Longest::default();
    let watch = Watch::start(&longest);
    let result = test();
    drop(watch);
    (result, longest.get())
}

/// [`judged`], saying each run not judged to `disturbed`: its number, and
/// the longest wait.
fn judge(test: &dyn Fn(), disturbed: &dyn Fn(usize, Duration)) {
    for run in 1..=RUNS {
        let longest = Longest::default();
        CURRENT.set(Some(longest.clone()));
        let watch = Watch::start(&longest);
        let outcome = catch_unwind(AssertUnwindSafe(test));
        drop(watch);
        CURRENT.set(None);
        let Err(failure) = outcome else {
            return;
        };
        let wait = longest.get();
        if wait < HELD_UP {
            println!("no thread waited longer than {wait:?} for a processor: it counts");
            resume_unwind(failure);
        }
        disturbed(run, wait);
    }
    panic!("the machine was too busy in each of {RUNS} runs to judge this");
}

/// Watches, while it lives, for threads that wait for a processor: by
/// threads of its own that sleep [`NAP`] at a time and see how much longer
/// it was, and on Linux by what the system says of every thread of the
/// program.
struct Watch {
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
}

impl Watch {
    fn start(longest: &Longest) -> Watch {
        let stop = Arc::new(AtomicBool::new(false));
        // Where the system says nothing of the others, more to see by.
        let watchers = if queued().is_empty() { 4 } else { 1 };
        let threads = (0..watchers)
            .map(|_| {
                let (longest, stop) = (longest.clone(), stop.clone());
                std::thread::spawn(move || watch(&longest, &stop))
            })
            .collect();
        Watch { stop, threads }
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

fn watch(longest: &Longest, stop: &AtomicBool) {
    let mut before = queued();
    while !stop.load(Ordering::Relaxed) {
        let start = Instant::now();
        std::thread::sleep(NAP);
        longest.saw(start.elapsed().saturating_sub(NAP));
        let now = queued();
        for (thread, wait) in &now {
            if let Some(was) = before.get(thread) {
                longest.saw(wait.saturating_sub(*was));
            }
        }
        before = now;
    }
}

/// How long each thread of this program has waited for a processor so far:
/// the second number of its `schedstat` (Linux; nothing elsewhere).
fn queued() -> HashMap<OsString, Duration> {
    let tasks = std::fs::read_dir("/proc/self/task").into_iter().flatten();
    let of = |task: std::fs::DirEntry| {
        let text = std::fs::read_to_string(task.path().join("schedstat")).ok()?;
        let wait = text.split_whitespace().nth(1)?.parse().ok()?;
        Some((task.file_name(), Duration::from_nanos(wait)))
    };
    tasks.flatten().filter_map(of).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    /// A test that fails only while it is held up is run again; one that
    /// fails each time does, whatever the machine does; and one that fails
    /// undisturbed is not run twice.
    #[test]
    fn a_disturbed_run_is_run_again_and_a_failure_is_not_hidden() {
        let (runs, told) = (Cell::new(0), Cell::new(0));
        judge(
            &|| {
                runs.set(runs.get() + 1);
                if runs.get() < 3 {
                    late_by(HELD_UP);
                    panic!("held up");
                }
            },
            &|run, _| told.set(run),
        );
        assert_eq!(told.get(), 2, "each is said");
        assert_eq!(runs.get(), 3);
        runs.set(0);
        let always = catch_unwind(AssertUnwindSafe(|| {
            judge(
                &|| {
                    runs.set(runs.get() + 1);
                    late_by(HELD_UP);
                    panic!("wrong");
                },
                &|run, _| told.set(run),
            );
        }));
        assert!(always.is_err());
        assert_eq!((runs.get(), told.get()), (RUNS, RUNS));
        // On a quiet machine this is one run; on a busy one, more.
        runs.set(0);
        let quiet = catch_unwind(AssertUnwindSafe(|| {
            judge(
                &|| {
                    runs.set(runs.get() + 1);
                    panic!("wrong");
                },
                &|_, _| (),
            );
        }));
        assert!(quiet.is_err());
        assert!((1..=RUNS).contains(&runs.get()));
        late_by(HELD_UP); // Outside a run it says nothing, and is no error.
    }
}
