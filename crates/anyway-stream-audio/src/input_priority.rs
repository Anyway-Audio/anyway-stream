// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Real-time priority for the thread that takes a sound input's audio (Linux).
//!
//! With ALSA that thread is cpal's, of ordinary priority: a busy computer holds it off, its
//! blocks are stamped late, and past the card's buffer audio is lost. So it is made real-time
//! from its own callback, by [`promote_current_thread_below`]: under the threads that send, play
//! and keep the clock, which interrupt it, however much it has to do.
//!
//! Not every such thread may be. It waits in `poll` for the device, and some devices are always
//! ready (ALSA's `null`) or ready with nothing to give: the thread then never waits, and a
//! real-time one would keep a processor from everything else, or the system would kill the
//! program for it (a limit on real-time threads that a sound server's library may have set).
//! What a device is called does not say which it is, as a name can stand for a chain of others.
//! What its thread does says it, so it is watched first, at ordinary priority:
//!
//! * over each [`WATCH_NS`] it must have waited at least once, and used under a quarter of the
//!   time. A spinning thread that is itself held off uses little, and still never waits;
//! * [`WATCHES`] times running: longer than [`Pacer`](crate::pace::Pacer) takes to find a device
//!   with no clock. One that was found so is never promoted, though its thread waits then.
//!
//! A device can change later, so a promoted thread is watched on:
//!
//! * every [`CHECK_NS`], from its callback: twice running without a wait, or with over half the
//!   time used, and it gets its ordinary priority back;
//! * so it does at the third error in a row with no audio between them, as cpal goes round
//!   without waiting then. A device that only had a bad moment, and works off what was held up,
//!   does both too, so after [`WATCHES_AGAIN`] good looks it is promoted again, which one that
//!   goes round never has;
//! * every [`DOG_NS`], from a thread above it ([`Watchdog`]): twice running over half
//!   the time used and no callback, and it is put back for good. So is found a device whose
//!   `poll` says ready, for ever, with neither audio nor an error.
//!
//! On a computer with one processor nothing could see that, or run beside it, so there the
//! thread stays as it is.

use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU8, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::JoinHandle;
#[cfg(target_os = "linux")]
use std::time::Duration;

#[cfg(target_os = "linux")]
use anyway_stream::net::local_now_ns;
use anyway_stream::realtime::{
    current_thread_use, demote_current_thread, promote_current_thread_below, ThreadUse,
};

/// One look at a thread of ordinary priority.
const WATCH_NS: i64 = 500_000_000;
/// So many good looks running before it is promoted.
const WATCHES: u8 = 6;
/// And so many before it is again, after errors: ten seconds.
const WATCHES_AGAIN: u8 = 20;
/// One look at a real-time thread, over at least [`CHECK_BLOCKS`].
const CHECK_NS: i64 = 20_000_000;
const CHECK_BLOCKS: u32 = 4;
/// So many errors with no audio between them, and the thread is going round.
const ERRORS: u32 = 3;
/// One look of the [`Watchdog`]: two are well under the 200 ms after which a real-time thread
/// that never waits may be the program's end.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const DOG_NS: i64 = 50_000_000;

/// The priority of the thread that takes an input's audio (see [`Input::priority`]).
///
/// [`Input::priority`]: crate::Input::priority
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputPriority {
    /// Ordinary so far: whether the thread waits for the device is being watched, for the first
    /// three seconds at least.
    Watching,
    /// Real-time.
    RealTime,
    /// Ordinary: the system refused real-time (on Linux it takes `CAP_SYS_NICE` or an `rtprio`
    /// limit).
    Refused,
    /// Ordinary, for good: the device has no clock of its own, or its thread was seen to go
    /// round without waiting, which a real-time thread must not.
    NeverWaits,
    /// Not asked for: left to the system's own sound threads (all but Linux).
    System,
    /// Ordinary, for good: this program has one processor, which a real-time thread could keep
    /// from everything else.
    OneProcessor,
}

const STATES: [InputPriority; 6] = [
    InputPriority::Watching,
    InputPriority::RealTime,
    InputPriority::Refused,
    InputPriority::NeverWaits,
    InputPriority::System,
    InputPriority::OneProcessor,
];

/// What the audio callback, the error callback, the watchdog and the input's owner share.
#[derive(Clone, Default)]
pub(crate) struct Shared(Arc<State>);

#[derive(Default)]
struct State {
    priority: AtomicU8,
    /// Errors since the last callback.
    errors: AtomicU32,
    /// Put back after errors: the watch begins again.
    again: AtomicBool,
    /// The input's stream was built again, on another thread: the watch begins afresh.
    moved: AtomicBool,
    /// Callbacks so far, and the number of the thread they came on when it was promoted.
    blocks: AtomicU32,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    thread: AtomicI32,
    dog: OnceLock<std::thread::Thread>,
}

impl Shared {
    pub fn get(&self) -> InputPriority {
        STATES[self.0.priority.load(Ordering::Acquire) as usize]
    }

    fn set(&self, priority: InputPriority) {
        self.0.priority.store(priority as u8, Ordering::Release);
    }

    /// From real-time to `priority`: whether it was real-time, so that one of the audio's thread
    /// and the watchdog puts it back.
    fn put_back(&self, priority: InputPriority) -> bool {
        let (from, to) = (InputPriority::RealTime as u8, priority as u8);
        let state = &self.0.priority;
        state
            .compare_exchange(from, to, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    /// Told of each error the device reports, on the thread that takes its audio (as cpal does
    /// with ALSA).
    pub fn error(&self) {
        self.error_on(&Calling);
    }

    fn error_on(&self, thread: &impl Thread) {
        let errors = self.0.errors.load(Ordering::Relaxed).saturating_add(1);
        self.0.errors.store(errors, Ordering::Relaxed);
        if errors >= ERRORS {
            self.watch_again(thread);
        }
    }

    /// The input's stream is about to be built again (its card opened at larger blocks), so its
    /// audio comes on another thread, of ordinary priority: that one is watched from the start,
    /// as a new input's is. The old one is gone and is not put back. Told before the new stream
    /// runs, on no audio thread.
    pub fn moved(&self) {
        let state = &self.0;
        if self.put_back(InputPriority::Watching) || self.get() == InputPriority::Watching {
            state.moved.store(true, Ordering::Relaxed);
        }
    }

    /// Puts it back to be promoted after [`WATCHES_AGAIN`] good looks.
    fn watch_again(&self, thread: &impl Thread) {
        if self.put_back(InputPriority::Watching) {
            thread.demote();
            self.0.again.store(true, Ordering::Relaxed);
        }
    }
}

/// Watches over an input's thread from one above it, for as long as this lives. Let
/// go after the input's stream.
#[derive(Default)]
pub(crate) struct Watchdog(Option<(Arc<AtomicBool>, JoinHandle<()>)>);

impl Drop for Watchdog {
    fn drop(&mut self) {
        if let Some((stop, thread)) = self.0.take() {
            stop.store(true, Ordering::Release);
            thread.thread().unpark();
            let _ = thread.join();
        }
    }
}

/// The parts for an input about to be opened: what is shared, its callback's watch, and the
/// watchdog. Where there is no watchdog, nothing is promoted.
pub(crate) fn start() -> (Shared, Watch, Watchdog) {
    let shared = Shared::default();
    let processors = std::thread::available_parallelism().map_or(1, usize::from);
    let dog = if !cfg!(target_os = "linux") {
        shared.set(InputPriority::System);
        Watchdog::default()
    } else if processors < 2 {
        shared.set(InputPriority::OneProcessor);
        Watchdog::default()
    } else {
        watch_over(&shared).unwrap_or_else(|_| {
            shared.set(InputPriority::System);
            Watchdog::default()
        })
    };
    (shared.clone(), Watch::new(shared), dog)
}

#[cfg(not(target_os = "linux"))]
fn watch_over(_: &Shared) -> std::io::Result<Watchdog> {
    Err(std::io::ErrorKind::Unsupported.into())
}

#[cfg(target_os = "linux")]
fn watch_over(shared: &Shared) -> std::io::Result<Watchdog> {
    use anyway_stream::realtime::{demote_thread, promote_current_thread, thread_cpu_ns};
    let stop = Arc::new(AtomicBool::new(false));
    let (shared, stopped) = (shared.clone(), stop.clone());
    let state = shared.0.clone();
    let thread = std::thread::Builder::new()
        .name("input-watch".into())
        .spawn(move || {
            // Above the input's own priority, or two inputs that go round keep it from looking.
            // Refused where theirs is.
            promote_current_thread(10_000_000, 100_000);
            let mut looks = Looks::default();
            while !stopped.load(Ordering::Acquire) {
                match shared.get() {
                    // Woken by the promotion.
                    InputPriority::Watching => {
                        looks = Looks::default();
                        std::thread::park_timeout(Duration::from_secs(1));
                    }
                    InputPriority::RealTime => {
                        let id = shared.0.thread.load(Ordering::Relaxed);
                        let blocks = shared.0.blocks.load(Ordering::Relaxed);
                        let spins = thread_cpu_ns(id)
                            .is_some_and(|cpu_ns| looks.look(local_now_ns(), blocks, cpu_ns));
                        if spins && shared.put_back(InputPriority::NeverWaits) {
                            demote_thread(id);
                        }
                        std::thread::park_timeout(Duration::from_nanos(DOG_NS as u64));
                    }
                    _ => return,
                }
            }
        })?;
    let _ = state.dog.set(thread.thread().clone());
    Ok(Watchdog(Some((stop, thread))))
}

/// What the watchdog has seen.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Default)]
struct Looks {
    /// When it last looked, the callbacks and the processor time by then.
    last: Option<(i64, u32, u64)>,
    bad: u8,
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
impl Looks {
    /// Whether the thread goes round: twice running over half the time used, and no callback.
    fn look(&mut self, now_ns: i64, blocks: u32, cpu_ns: u64) -> bool {
        let Some((then_ns, before, used_ns)) = self.last else {
            self.last = Some((now_ns, blocks, cpu_ns));
            return false;
        };
        let passed_ns = now_ns.saturating_sub(then_ns);
        if (0..DOG_NS / 2).contains(&passed_ns) {
            return false; // Woken early.
        }
        self.last = Some((now_ns, blocks, cpu_ns));
        let used_ns = cpu_ns.saturating_sub(used_ns);
        let bad = passed_ns > 0 && blocks == before && used_ns > passed_ns as u64 / 2;
        self.bad = if bad { self.bad + 1 } else { 0 };
        self.bad >= 2
    }
}

/// The thread that is looked at.
trait Thread {
    fn used(&self) -> Option<ThreadUse>;
    fn promote(&self) -> bool;
    fn demote(&self);
}

/// The calling one.
struct Calling;

impl Thread for Calling {
    fn used(&self) -> Option<ThreadUse> {
        // Android's sound threads are the system's, with priorities of their own.
        cfg!(target_os = "linux").then(current_thread_use).flatten()
    }

    fn promote(&self) -> bool {
        // The usual block and far more than it takes. Linux does not ask.
        promote_current_thread_below(10_000_000, 1_000_000)
    }

    fn demote(&self) {
        demote_current_thread();
    }
}

/// Kept by the input's callback: no lock, no memory asked for.
pub(crate) struct Watch {
    shared: Shared,
    /// When this look began, and what the thread had used by then.
    from: Option<(i64, ThreadUse)>,
    /// Callbacks since.
    blocks: u32,
    /// Good looks running, or bad ones once it is real-time.
    running: u8,
    /// So many good ones and it is promoted.
    needed: u8,
}

impl Watch {
    fn new(shared: Shared) -> Watch {
        Watch {
            shared,
            from: None,
            blocks: 0,
            running: 0,
            needed: WATCHES,
        }
    }

    /// Told of each callback, on its thread, at local time `now_ns`; `paced` when the device was
    /// found to have no clock.
    pub fn block(&mut self, now_ns: i64, paced: bool) {
        self.block_on(&Calling, now_ns, paced);
    }

    fn block_on(&mut self, thread: &impl Thread, now_ns: i64, paced: bool) {
        let state = &self.shared.0;
        state.errors.store(0, Ordering::Relaxed);
        let blocks = state.blocks.load(Ordering::Relaxed);
        state
            .blocks
            .store(blocks.wrapping_add(1), Ordering::Relaxed);
        if state.again.swap(false, Ordering::Relaxed) {
            (self.from, self.blocks, self.running) = (None, 0, 0);
            self.needed = WATCHES_AGAIN;
        }
        if state.moved.swap(false, Ordering::Relaxed) {
            (self.from, self.blocks, self.running) = (None, 0, 0);
            self.needed = WATCHES;
        }
        let real_time = match self.shared.get() {
            InputPriority::Watching => false,
            InputPriority::RealTime => true,
            _ => return,
        };
        if paced {
            return self.never(thread);
        }
        self.blocks = self.blocks.saturating_add(1);
        if let Some((from_ns, _)) = self.from {
            let (least_ns, least) = if real_time {
                (CHECK_NS, CHECK_BLOCKS)
            } else {
                (WATCH_NS, 1)
            };
            // A clock set back begins the look again.
            let passed_ns = now_ns.saturating_sub(from_ns);
            if passed_ns >= 0 && (passed_ns < least_ns || self.blocks < least) {
                return;
            }
        }
        let Some(used) = thread.used() else {
            self.shared.set(InputPriority::System);
            return;
        };
        self.blocks = 0;
        let Some((from_ns, before)) = self.from.replace((now_ns, used)) else {
            return;
        };
        let Ok(passed_ns) = u64::try_from(now_ns.saturating_sub(from_ns)) else {
            return;
        };
        let cpu_ns = used.cpu_ns.saturating_sub(before.cpu_ns);
        let waited = used.waits > before.waits;
        if real_time {
            let spins = !waited || cpu_ns > passed_ns / 2;
            self.running = if spins { self.running + 1 } else { 0 };
            if self.running >= 2 {
                self.shared.watch_again(thread);
            }
            return;
        }
        let good = waited && cpu_ns < passed_ns / 4;
        self.running = if good { self.running + 1 } else { 0 };
        if self.running >= self.needed {
            self.running = 0;
            #[cfg(target_os = "linux")]
            state.thread.store(
                anyway_stream::realtime::current_thread_id(),
                Ordering::Relaxed,
            );
            let state = if thread.promote() {
                InputPriority::RealTime
            } else {
                InputPriority::Refused
            };
            self.shared.set(state);
            if let Some(dog) = self.shared.0.dog.get() {
                dog.unpark();
            }
        }
    }

    fn never(&self, thread: &impl Thread) {
        if self.shared.put_back(InputPriority::NeverWaits) {
            thread.demote();
        }
        self.shared.set(InputPriority::NeverWaits);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    const MS: i64 = 1_000_000;

    /// A thread that is told what it uses, and counts what is asked of it.
    #[derive(Default)]
    struct Fake {
        used: Cell<ThreadUse>,
        unknown: bool,
        refuses: bool,
        promoted: Cell<u32>,
        demoted: Cell<u32>,
    }

    impl Thread for Fake {
        fn used(&self) -> Option<ThreadUse> {
            (!self.unknown).then(|| self.used.get())
        }
        fn promote(&self) -> bool {
            self.promoted.set(self.promoted.get() + 1);
            !self.refuses
        }
        fn demote(&self) {
            self.demoted.set(self.demoted.get() + 1);
        }
    }

    struct Run {
        thread: Fake,
        watch: Watch,
        now: i64,
    }

    impl Run {
        fn new(thread: Fake) -> Run {
            Run {
                thread,
                watch: Watch::new(Shared::default()),
                now: 5_000 * MS,
            }
        }

        /// Callbacks for `ms`, each `every_ns` after the last, using `cpu_ns` and waiting `waits`
        /// times for each.
        fn run(&mut self, ms: i64, every_ns: i64, cpu_ns: i64, waits: u64) -> InputPriority {
            let until = self.now + ms * MS;
            while self.now < until {
                self.now += every_ns;
                let used = self.thread.used.get();
                self.thread.used.set(ThreadUse::new(
                    used.cpu_ns + cpu_ns as u64,
                    used.waits + waits,
                ));
                self.watch.block_on(&self.thread, self.now, false);
            }
            self.watch.shared.get()
        }

        fn asked(&self) -> (u32, u32) {
            (self.thread.promoted.get(), self.thread.demoted.get())
        }
    }

    #[test]
    fn a_card_that_is_waited_for_is_promoted_once() {
        for every_ns in [MS / 3, 10 * MS, 100 * MS, 700 * MS] {
            let mut card = Run::new(Fake::default());
            assert_eq!(
                card.run(2_900, every_ns, 20_000, 1),
                InputPriority::Watching
            );
            assert_eq!(
                card.run(60_000, every_ns, 20_000, 1),
                InputPriority::RealTime
            );
            assert_eq!(card.asked(), (1, 0));
        }
    }

    /// A stream built again (its card opened at larger blocks) runs on a new thread: that one is
    /// watched and promoted as a new input's is, in about three seconds, and the old one, gone,
    /// is not put back.
    #[test]
    fn a_stream_built_again_has_its_new_thread_promoted() {
        let mut card = Run::new(Fake::default());
        assert_eq!(card.run(5_000, 10 * MS, 20_000, 1), InputPriority::RealTime);
        card.watch.shared.moved();
        assert_eq!(card.watch.shared.get(), InputPriority::Watching);
        card.thread = Fake::default();
        assert_eq!(card.run(2_900, 10 * MS, 20_000, 1), InputPriority::Watching);
        assert_eq!(card.run(1_000, 10 * MS, 20_000, 1), InputPriority::RealTime);
        assert_eq!(card.asked(), (1, 0));
        // One the system refused stays refused.
        let mut refused = Run::new(Fake {
            refuses: true,
            ..Fake::default()
        });
        assert_eq!(
            refused.run(5_000, 10 * MS, 20_000, 1),
            InputPriority::Refused
        );
        refused.watch.shared.moved();
        assert_eq!(refused.watch.shared.get(), InputPriority::Refused);
    }

    /// Several blocks at each wake (a sound server's plug-in with a long quantum) are no spinning.
    #[test]
    fn blocks_that_come_in_bursts_are_waited_for() {
        let mut card = Run::new(Fake::default());
        for _ in 0..200 {
            card.run(150, 150 * MS, 20_000, 1);
            card.run(1, MS / 16, 20_000, 0);
        }
        assert_eq!(card.watch.shared.get(), InputPriority::RealTime);
        assert_eq!(card.asked(), (1, 0));
    }

    #[test]
    fn a_thread_that_never_waits_is_never_promoted() {
        // All its time used; and held off by others, so that little is.
        for cpu_ns in [MS, MS / 50] {
            let mut null = Run::new(Fake::default());
            assert_eq!(null.run(60_000, MS, cpu_ns, 0), InputPriority::Watching);
            assert_eq!(null.asked(), (0, 0));
        }
        // It waits now and then, and goes round between.
        let mut busy = Run::new(Fake::default());
        assert_eq!(
            busy.run(60_000, 10 * MS, 9 * MS, 1),
            InputPriority::Watching
        );
        assert_eq!(busy.asked(), (0, 0));
    }

    /// Paced, its thread waits, as we make it.
    #[test]
    fn a_device_with_no_clock_is_never_promoted() {
        let mut null = Run::new(Fake::default());
        null.run(2_000, MS, MS, 0);
        null.watch.block_on(&null.thread, null.now, true);
        assert_eq!(null.run(60_000, 10 * MS, 0, 1), InputPriority::NeverWaits);
        assert_eq!(null.asked(), (0, 0));
    }

    #[test]
    fn a_real_time_thread_that_begins_to_spin_is_put_back_soon() {
        let mut card = Run::new(Fake::default());
        card.run(4_000, 10 * MS, 20_000, 1);
        assert_eq!(card.asked(), (1, 0));
        // Once is not enough.
        card.run(40, 10 * MS, 20_000, 0);
        card.run(100, 10 * MS, 20_000, 1);
        assert_eq!(card.asked(), (1, 0));
        assert_eq!(card.run(100, MS, MS, 0), InputPriority::Watching);
        assert_eq!(card.run(60_000, MS, MS, 0), InputPriority::Watching);
        assert_eq!(card.asked(), (1, 1));
        // It only had a lump to work off: ten good seconds.
        assert_eq!(card.run(9_900, 10 * MS, 20_000, 1), InputPriority::Watching);
        assert_eq!(card.run(700, 10 * MS, 20_000, 1), InputPriority::RealTime);
        assert_eq!(card.asked(), (2, 1));
    }

    /// Three errors with no audio between them, as after a bad moment: put back, and promoted again
    /// after ten seconds, as often as it happens. A device that spins then is not.
    #[test]
    fn errors_with_no_audio_between_them_put_it_back_for_a_while() {
        let mut card = Run::new(Fake::default());
        (0..5).for_each(|_| card.watch.shared.error_on(&card.thread));
        assert_eq!(card.run(4_000, 10 * MS, 20_000, 1), InputPriority::RealTime);
        for _ in 0..10 {
            card.watch.shared.error_on(&card.thread);
            card.watch.shared.error_on(&card.thread);
            card.run(10, 10 * MS, 20_000, 1);
        }
        assert_eq!(card.asked(), (1, 0));
        for time in 1..4 {
            (0..5).for_each(|_| card.watch.shared.error_on(&card.thread));
            assert_eq!(card.asked(), (time, time));
            assert_eq!(card.run(9_900, 10 * MS, 20_000, 1), InputPriority::Watching);
            assert_eq!(card.run(700, 10 * MS, 20_000, 1), InputPriority::RealTime);
            assert_eq!(card.asked(), (time + 1, time));
        }
        (0..3).for_each(|_| card.watch.shared.error_on(&card.thread));
        assert_eq!(card.run(60_000, MS, MS, 0), InputPriority::Watching);
        assert_eq!(card.asked(), (4, 4));
    }

    #[test]
    fn the_watchdog_tells_going_round_from_a_long_block_and_from_waiting() {
        let looks = |blocks: &[u32], cpu_ms: &[u64]| {
            let mut looks = Looks::default();
            let mut used = 0;
            (0..blocks.len()).any(|n| {
                used += cpu_ms[n % cpu_ms.len()] * 1_000_000;
                looks.look(n as i64 * DOG_NS, blocks[n], used)
            })
        };
        assert!(looks(&[7, 7, 7], &[50]));
        assert!(!looks(&[7, 7], &[50]), "once is not enough");
        assert!(!looks(&[7, 7, 8, 8, 9, 9], &[50]), "it gives audio");
        assert!(!looks(&[7; 50], &[1]), "it waits");
        assert!(!looks(&[7; 50], &[50, 1]), "a long block now and then");
    }

    /// With real threads: one that waits for three seconds, and then goes round with no callback,
    /// is put back by the watchdog (where the system lets it be promoted at all).
    #[test]
    #[cfg(target_os = "linux")]
    fn a_real_thread_that_goes_round_in_silence_is_put_back() {
        let (shared, mut watch, dog) = start();
        let policy = std::thread::spawn({
            let shared = shared.clone();
            move || {
                let begun = std::time::Instant::now();
                while shared.get() == InputPriority::Watching && begun.elapsed().as_secs() < 20 {
                    std::thread::sleep(Duration::from_millis(5));
                    watch.block(local_now_ns(), false);
                }
                let was = shared.get();
                let begun = std::time::Instant::now();
                while shared.get() == InputPriority::RealTime && begun.elapsed().as_secs() < 5 {}
                (was, shared.get(), begun.elapsed())
            }
        });
        let (was, is, took) = policy.join().unwrap();
        eprintln!("{was:?}, then {is:?} after {took:?}");
        match was {
            InputPriority::RealTime => assert_eq!(is, InputPriority::NeverWaits),
            InputPriority::Refused | InputPriority::OneProcessor => assert_eq!(is, was),
            _ => panic!("{was:?}"),
        }
        drop(dog);
    }

    #[test]
    fn refused_or_unknown_is_not_asked_again() {
        let mut card = Run::new(Fake {
            refuses: true,
            ..Fake::default()
        });
        assert_eq!(card.run(60_000, 10 * MS, 0, 1), InputPriority::Refused);
        assert_eq!(card.asked(), (1, 0));
        let mut card = Run::new(Fake {
            unknown: true,
            ..Fake::default()
        });
        assert_eq!(card.run(60_000, 10 * MS, 0, 1), InputPriority::System);
        assert_eq!(card.asked(), (0, 0));
    }

    #[test]
    fn a_clock_set_back_stops_nothing() {
        let mut card = Run::new(Fake::default());
        card.run(1_000, 10 * MS, 20_000, 1);
        card.now -= 3_600_000 * MS;
        assert_eq!(card.run(4_000, 10 * MS, 20_000, 1), InputPriority::RealTime);
    }

    /// Real threads: one sleeps between its blocks and one goes round.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_real_thread_is_told_by_what_it_does() {
        let run = |sleeps: bool| {
            std::thread::spawn(move || {
                let (shared, mut watch, _dog) = start();
                let begun = std::time::Instant::now();
                while begun.elapsed().as_millis() < 4_500 {
                    if sleeps {
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    watch.block(begun.elapsed().as_nanos() as i64, false);
                }
                shared.get()
            })
        };
        let (sleeps, spins) = (run(true), run(false));
        let sleeps = sleeps.join().unwrap();
        assert!(
            matches!(
                sleeps,
                InputPriority::RealTime | InputPriority::Refused | InputPriority::OneProcessor
            ),
            "{sleeps:?}"
        );
        let spins = spins.join().unwrap();
        assert!(
            matches!(spins, InputPriority::Watching | InputPriority::OneProcessor),
            "{spins:?}"
        );
    }
}
