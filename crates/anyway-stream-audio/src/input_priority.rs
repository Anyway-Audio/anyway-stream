// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Real-time priority for the thread that takes a sound input's audio (Linux).
//!
//! With ALSA that thread is cpal's, of ordinary priority: a busy computer holds it off, its
//! blocks are stamped late, and past the card's buffer audio is lost. So it is made real-time
//! from its own callback, by [`promote_current_thread`], as the threads that keep time are.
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
//! A device can change later, so a promoted thread is watched on, every [`CHECK_NS`]: twice
//! running without a wait, or with over half the time used, and it gets its ordinary priority
//! back for good. So it does at the third error in a row with no audio between them, as cpal
//! goes round without waiting then. What is not seen: a device whose `poll` says ready, for ever,
//! with neither audio nor an error (no callback runs). Linux keeps 5 % of a processor for the
//! others in that case, unless told not to.

use std::sync::atomic::{AtomicU32, AtomicU8, Ordering};
use std::sync::Arc;

use anyway_stream::realtime::{
    current_thread_use, demote_current_thread, promote_current_thread, ThreadUse,
};

/// One look at a thread of ordinary priority.
const WATCH_NS: i64 = 500_000_000;
/// So many good looks running before it is promoted.
const WATCHES: u8 = 6;
/// One look at a real-time thread, over at least [`CHECK_BLOCKS`].
const CHECK_NS: i64 = 20_000_000;
const CHECK_BLOCKS: u32 = 4;
/// So many errors with no audio between them, and the thread is going round.
const ERRORS: u32 = 3;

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
}

const STATES: [InputPriority; 5] = [
    InputPriority::Watching,
    InputPriority::RealTime,
    InputPriority::Refused,
    InputPriority::NeverWaits,
    InputPriority::System,
];

/// What the audio callback, the error callback and the input's owner share.
#[derive(Clone, Default)]
pub(crate) struct Shared(Arc<(AtomicU8, AtomicU32)>);

impl Shared {
    pub fn get(&self) -> InputPriority {
        STATES[self.0 .0.load(Ordering::Relaxed) as usize]
    }

    fn set(&self, priority: InputPriority) {
        self.0 .0.store(priority as u8, Ordering::Relaxed);
    }

    /// Told of each error the device reports, on the thread that takes its audio (as cpal does
    /// with ALSA).
    pub fn error(&self) {
        self.error_on(&Calling);
    }

    fn error_on(&self, thread: &impl Thread) {
        let errors = self.0 .1.load(Ordering::Relaxed).saturating_add(1);
        self.0 .1.store(errors, Ordering::Relaxed);
        if errors >= ERRORS && self.get() == InputPriority::RealTime {
            thread.demote();
            self.set(InputPriority::NeverWaits);
        }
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
        promote_current_thread(10_000_000, 1_000_000)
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
}

impl Watch {
    pub fn new(shared: Shared) -> Watch {
        Watch {
            shared,
            from: None,
            blocks: 0,
            running: 0,
        }
    }

    /// Told of each callback, on its thread, at local time `now_ns`; `paced` when the device was
    /// found to have no clock.
    pub fn block(&mut self, now_ns: i64, paced: bool) {
        self.block_on(&Calling, now_ns, paced);
    }

    fn block_on(&mut self, thread: &impl Thread, now_ns: i64, paced: bool) {
        self.shared.0 .1.store(0, Ordering::Relaxed);
        let real_time = match self.shared.get() {
            InputPriority::Watching => false,
            InputPriority::RealTime => true,
            _ => return,
        };
        if paced {
            return self.never(thread, real_time);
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
                self.never(thread, true);
            }
            return;
        }
        let good = waited && cpu_ns < passed_ns / 4;
        self.running = if good { self.running + 1 } else { 0 };
        if self.running >= WATCHES {
            self.running = 0;
            self.shared.set(if thread.promote() {
                InputPriority::RealTime
            } else {
                InputPriority::Refused
            });
        }
    }

    fn never(&self, thread: &impl Thread, real_time: bool) {
        if real_time {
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
    fn a_real_time_thread_that_begins_to_spin_is_put_back_soon_and_for_good() {
        let mut card = Run::new(Fake::default());
        card.run(4_000, 10 * MS, 20_000, 1);
        assert_eq!(card.asked(), (1, 0));
        // Once is not enough.
        card.run(40, 10 * MS, 20_000, 0);
        card.run(100, 10 * MS, 20_000, 1);
        assert_eq!(card.asked(), (1, 0));
        assert_eq!(card.run(100, MS, MS, 0), InputPriority::NeverWaits);
        card.run(60_000, 10 * MS, 20_000, 1);
        assert_eq!(card.asked(), (1, 1));
    }

    #[test]
    fn errors_with_no_audio_between_them_put_it_back() {
        let mut card = Run::new(Fake::default());
        (0..5).for_each(|_| card.watch.shared.error_on(&card.thread));
        card.run(4_000, 10 * MS, 20_000, 1);
        for _ in 0..10 {
            card.watch.shared.error_on(&card.thread);
            card.watch.shared.error_on(&card.thread);
            card.run(10, 10 * MS, 20_000, 1);
        }
        assert_eq!(card.asked(), (1, 0));
        (0..5).for_each(|_| card.watch.shared.error_on(&card.thread));
        assert_eq!(card.asked(), (1, 1));
        assert_eq!(card.watch.shared.get(), InputPriority::NeverWaits);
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
                let shared = Shared::default();
                let mut watch = Watch::new(shared.clone());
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
            matches!(sleeps, InputPriority::RealTime | InputPriority::Refused),
            "{sleeps:?}"
        );
        assert_eq!(spins.join().unwrap(), InputPriority::Watching);
    }
}
