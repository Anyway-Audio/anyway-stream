// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Noticing that the machine slept.
//!
//! Anyway Stream times everything on [`crate::net::local_now_ns`], a clock
//! that stops while the machine sleeps (suspend to RAM, s2idle, macOS
//! sleep). It must: intervals of awake operation (a packet every
//! millisecond, a PTP fit) are only right on a clock that does not jump.
//! But then nothing on that clock can tell that a sleep happened, and a
//! map from it to PTP time made before the sleep is wrong after it by
//! the time slept.
//!
//! So a second clock that runs on through sleep is read beside it, and
//! only to notice sleeps, never to time anything: [`slept_ns`] is how far
//! that clock has run ahead of the local one since boot, and
//! [`SleepWatch`] says when that grew. [`monitor`] is the process's one
//! record of the sleeps, which everything in Anyway Stream reads through a
//! [`SleepCursor`] of its own, so that a PTP service and every stream timed
//! by it agree on whether, and how often, the machine slept.
//!
//! - **Linux and Android**: `CLOCK_BOOTTIME` less `CLOCK_MONOTONIC`. clock_gettime(2):
//!   `CLOCK_MONOTONIC` "does not count time that the system is
//!   suspended", and `CLOCK_BOOTTIME` is "identical to CLOCK_MONOTONIC,
//!   except that it also includes any time that the system is suspended".
//!   Both take the same frequency adjustments (NTP's slewing), so their
//!   difference changes only when the kernel adds the time a suspend took.
//!   The local clock itself is `CLOCK_MONOTONIC_RAW` (see
//!   [`crate::net::LOCAL_CLOCK`]), which no NTP daemon moves and which
//!   also stops in a suspend; it has no through-sleep twin, so the pair
//!   is read on `CLOCK_MONOTONIC`, whose slewing cancels in the difference.
//!   The amount the kernel adds comes from its persistent clock and may be
//!   off (the wall clock is often a second or more wrong after a wake):
//!   it serves only to notice the sleep, and to move on a time that is
//!   served without a master; a follower measures afresh.
//! - **macOS**: `CLOCK_MONOTONIC_RAW` less `CLOCK_UPTIME_RAW`. Apple's
//!   documentation of `mach_continuous_time`: "a clock that increments
//!   monotonically in tick units ..., including while the system is
//!   asleep", and "Prefer to use the equivalent
//!   clock_gettime_nsec_np(CLOCK_MONOTONIC_RAW)"; of `mach_absolute_time`:
//!   "this clock does not increment while the system is asleep", the
//!   equivalent being `CLOCK_UPTIME_RAW`, which is the local clock there.
//!   Neither is adjusted by NTP. **UNVERIFIED on a Mac**: it builds and
//!   passes clippy for macOS, but has not been run there, asleep or awake.
//! - **Windows**: interrupt time less unbiased interrupt time, which
//!   "does not include time the system spends in sleep or hibernation"
//!   (see `windows/clock.rs` for the sources). **UNTESTED ON A REAL
//!   MACHINE**: built and linted for Windows, and unit-tested on CI's
//!   runner, which does not sleep.
//! - **Elsewhere**: no reading ([`slept_ns`] gives `None`), so no sleep is
//!   ever reported, and Anyway Stream behaves there as it did before.
//!
//! What it cannot see: a virtual machine paused by its host, or a process
//! stopped (`SIGSTOP`, a debugger), where neither clock of the pair moves
//! apart. That is no worse than before.

use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};

/// A growth of [`slept_ns`] larger than this is a sleep: 50 ms.
///
/// Why 50 ms. Nothing but a sleep moves the difference: both clocks of
/// the pair take the same adjustments (see the module's notes), so NTP
/// slewing, at up to 500 ppm, adds nothing to it. What remains is the
/// reading itself: the two clocks are read one after the other, and a
/// thread preempted between the reads sees the gap as sleep. [`slept_ns`]
/// brackets the through-sleep reading between two of the local clock and
/// keeps the tightest of three tries, so its error is half that bracket:
/// tens of nanoseconds normally, and to reach 50 ms all three tries would
/// each have to be preempted for over 100 ms. A real suspend is expected
/// to last far longer than 50 ms (not measured here: no machine was
/// suspended in writing this).
/// And 50 ms is the step a PTP follower already takes as a jump
/// (`crate::follower`): a sleep shorter than that leaves an error the
/// follower's own fit absorbs, so missing one costs little, while a false
/// report costs a following clock a relock (about a second without a
/// time, and a send holds that long). It costs a *serving* clock more: it
/// goes silent for its 6 s listening period, so its followers, after their
/// own receipt time-out (6 s and more), lose it as master, and those that
/// may serve take over meanwhile; it then follows whoever serves and takes
/// the role back without a step (see `OrdinaryClock::resumed`). So a false
/// report is worth avoiding, and it is unlikely: it needs the preemptions
/// above, or a system that moves the pair apart while awake, which neither
/// documentation allows.
pub const SLEEP_THRESHOLD_NS: i64 = 50_000_000;

/// A bracket of the local clock tighter than this is taken at once.
const TIGHT_BRACKET_NS: i64 = 1_000_000;

/// How long this machine has slept since it booted, in nanoseconds, as
/// far as it can be told: the through-sleep clock less the local one (see
/// the module's notes). Only its growth means anything. `None` where it
/// cannot be read (any system but Linux, Android, macOS and Windows).
///
/// Cost: six clock reads at most (three normally), each through the vDSO
/// on Linux and the commpage on macOS, without entering the kernel; no
/// allocation, no lock. Safe on a real-time thread.
pub fn slept_ns() -> Option<i64> {
    let mut best: Option<(i64, i64)> = None;
    for _ in 0..3 {
        let (before, through, after) = read_pair()?;
        let bracket = after.saturating_sub(before);
        let slept = through.saturating_sub(before.saturating_add(bracket / 2));
        if best.is_none_or(|(tightest, _)| bracket < tightest) {
            best = Some((bracket, slept));
        }
        if bracket <= TIGHT_BRACKET_NS {
            break;
        }
    }
    best.map(|(_, slept)| slept)
}

/// A clock that runs on through sleep, in nanoseconds: the local clock
/// plus [`slept_ns`]. Only differences mean anything. For timing what a
/// person means by "for 60 seconds" (`--seconds`), never packets or PTP.
/// Where [`slept_ns`] cannot be read it is the local clock.
pub fn through_sleep_ns() -> i64 {
    crate::net::local_now_ns().saturating_add(slept_ns().unwrap_or(0))
}

#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios"
))]
// The fields are 32 bits wide on some targets (32-bit Linux).
#[allow(clippy::unnecessary_cast)]
fn read(clock: libc::clockid_t) -> i64 {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: writes one timespec; both clocks read here exist on every
    // supported version of the system (Linux 2.6.39, macOS 10.12).
    unsafe { libc::clock_gettime(clock, &mut time) };
    (time.tv_sec as i64)
        .saturating_mul(1_000_000_000)
        .saturating_add(time.tv_nsec as i64)
}

/// The local clock, the through-sleep clock, the local clock again.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn read_pair() -> Option<(i64, i64, i64)> {
    let before = read(libc::CLOCK_MONOTONIC);
    let through = read(libc::CLOCK_BOOTTIME);
    let after = read(libc::CLOCK_MONOTONIC);
    Some((before, through, after))
}

/// The local clock, the through-sleep clock, the local clock again.
/// UNVERIFIED: not run on a Mac.
#[cfg(any(target_os = "macos", target_os = "ios"))]
fn read_pair() -> Option<(i64, i64, i64)> {
    let before = read(libc::CLOCK_UPTIME_RAW);
    let through = read(libc::CLOCK_MONOTONIC_RAW);
    let after = read(libc::CLOCK_UPTIME_RAW);
    Some((before, through, after))
}

// Windows: unbiased interrupt time, interrupt time, unbiased again.
// UNTESTED ON A REAL MACHINE.
#[cfg(windows)]
use crate::windows::clock::read_pair;

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios",
    windows
)))]
fn read_pair() -> Option<(i64, i64, i64)> {
    None
}

/// Says when the machine slept, from successive readings of [`slept_ns`].
///
/// Pure: feed it readings with [`SleepWatch::observe`] (tests), or let
/// [`SleepWatch::check`] read the system. The first reading only sets
/// where it starts. After that, a reading more than
/// [`SLEEP_THRESHOLD_NS`] above the last reported one is a sleep, reported
/// once with how long it was. Growth below the threshold is kept, not
/// forgotten, so several short sleeps add up and are reported together
/// once they pass it. A reading a little below the last (which the system
/// clocks never give, but a reading torn by preemption can) moves the
/// start down and reports nothing; one [`SLEEP_THRESHOLD_NS`] or more below
/// is ignored (in a [`SleepMonitor`] it is a reading taken before a sleep
/// another thread has recorded since).
///
/// A watch of its own sees growth from its own last report: two watches
/// read at different times can disagree on whether a sleep happened (one
/// sees 30 ms and 30 ms, the other 25 ms after). What must agree reads
/// [`monitor`] instead.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SleepWatch {
    last: Option<i64>,
}

impl SleepWatch {
    /// A watch that has seen nothing yet.
    pub const fn new() -> Self {
        SleepWatch { last: None }
    }

    /// Takes a reading of [`slept_ns`]; returns how long the machine slept
    /// since the last report, in nanoseconds, when that passes
    /// [`SLEEP_THRESHOLD_NS`].
    pub fn observe(&mut self, slept_ns: i64) -> Option<i64> {
        match judge(self.last, slept_ns) {
            Judged::Start => {
                self.last = Some(slept_ns);
                None
            }
            Judged::Slept(grown) => {
                self.last = Some(slept_ns);
                Some(grown)
            }
            Judged::Nothing => None,
        }
    }

    /// [`SleepWatch::observe`] of [`slept_ns`] now; never reports where
    /// that cannot be read. Safe on a real-time thread (see [`slept_ns`]).
    pub fn check(&mut self) -> Option<i64> {
        self.observe(slept_ns()?)
    }
}

/// What a reading says, against the last reported one.
enum Judged {
    /// Where counting starts: the first reading, or one a little below
    /// the last (less than [`SLEEP_THRESHOLD_NS`]). One further below is
    /// stale (taken before a sleep another reader recorded) and is
    /// `Nothing`: moving the start back to it would record that sleep
    /// twice.
    Start,
    /// A sleep of this long.
    Slept(i64),
    Nothing,
}

fn judge(last: Option<i64>, reading: i64) -> Judged {
    let Some(last) = last else {
        return Judged::Start;
    };
    let grown = reading.saturating_sub(last);
    if grown > SLEEP_THRESHOLD_NS {
        Judged::Slept(grown)
    } else if grown < 0 && grown > -SLEEP_THRESHOLD_NS {
        Judged::Start
    } else {
        Judged::Nothing
    }
}

/// No reading taken yet.
const NO_BASELINE: i64 = i64::MIN;

/// A record of the machine's sleeps that any number of threads share:
/// whichever reads [`slept_ns`] first after a sleep records it, against
/// one baseline, so that all its readers agree on how many sleeps there
/// were. The process has one, [`monitor`]; tests make their own. The rule
/// is [`SleepWatch`]'s. Lock-free: a few atomic operations; no allocation.
#[derive(Debug)]
pub struct SleepMonitor {
    /// The reading at the last sleep recorded (or the first reading).
    baseline: AtomicI64,
    /// The sleeps recorded, and their total length.
    count: AtomicU64,
    total: AtomicI64,
    /// Records being written, and records written: a reader takes the
    /// count and total as one only when none was being written and none
    /// was written while it read them. `writing` is raised before the
    /// baseline moves, so that it is a sign of a sleep to anyone who reads
    /// between the move and the count ([`SleepCursor::recording`]).
    writing: AtomicU64,
    written: AtomicU64,
    /// Sleep added to every reading by a test.
    fake: AtomicI64,
}

static PROCESS: SleepMonitor = SleepMonitor::new();

/// This process's record of the machine's sleeps.
pub fn monitor() -> &'static SleepMonitor {
    &PROCESS
}

impl Default for SleepMonitor {
    fn default() -> Self {
        Self::new()
    }
}

impl SleepMonitor {
    /// A record with nothing in it.
    pub const fn new() -> Self {
        SleepMonitor {
            baseline: AtomicI64::new(NO_BASELINE),
            count: AtomicU64::new(0),
            total: AtomicI64::new(0),
            writing: AtomicU64::new(0),
            written: AtomicU64::new(0),
            fake: AtomicI64::new(0),
        }
    }

    fn reading(&self) -> Option<i64> {
        let fake = self.fake.load(Ordering::SeqCst);
        match slept_ns() {
            Some(slept) => Some(slept.saturating_add(fake)),
            None => (fake != 0).then_some(fake),
        }
    }

    /// Reads [`slept_ns`] and records a sleep if there was one; gives the
    /// number of sleeps recorded. Safe on a real-time thread.
    pub fn poll(&self) -> u64 {
        if let Some(reading) = self.reading() {
            self.record(reading);
        }
        self.count.load(Ordering::SeqCst)
    }

    /// Records what `reading`, taken at any time before, says. Apart from
    /// [`SleepMonitor::poll`] so that a test can take readings and record
    /// them in any order threads could.
    fn record(&self, reading: i64) {
        {
            loop {
                let base = self.baseline.load(Ordering::SeqCst);
                let last = (base != NO_BASELINE).then_some(base);
                let grown = match judge(last, reading) {
                    Judged::Nothing => break,
                    Judged::Start => None,
                    Judged::Slept(grown) => Some(grown),
                };
                // A sleep is said to be under way before the baseline moves:
                // a reader after the move sees no growth against it, and
                // the old count, until the count is written, so it must
                // see `writing` raised meanwhile (`SleepCursor::recording`).
                if grown.is_some() {
                    self.writing.fetch_add(1, Ordering::SeqCst);
                }
                // Only one reader moves the baseline from where it was;
                // the others look again.
                let swapped = self
                    .baseline
                    .compare_exchange(base, reading, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok();
                if swapped {
                    #[cfg(test)]
                    tests::between_swap_and_count();
                    if let Some(grown) = grown {
                        self.total.fetch_add(grown, Ordering::SeqCst);
                        self.count.fetch_add(1, Ordering::SeqCst);
                        self.written.fetch_add(1, Ordering::SeqCst);
                    }
                }
                if grown.is_some() {
                    self.writing.fetch_sub(1, Ordering::SeqCst);
                }
                if swapped {
                    break;
                }
            }
        }
    }

    /// The sleeps recorded so far.
    pub fn sleeps(&self) -> u64 {
        self.count.load(Ordering::SeqCst)
    }

    /// The count of sleeps and their total, read as one: `None` if a sleep
    /// was being recorded meanwhile (a few atomic operations; try again).
    fn snapshot(&self) -> Option<(u64, i64)> {
        let written = self.written.load(Ordering::SeqCst);
        if self.writing.load(Ordering::SeqCst) != 0 {
            return None;
        }
        let count = self.count.load(Ordering::SeqCst);
        let total = self.total.load(Ordering::SeqCst);
        let still = self.writing.load(Ordering::SeqCst) == 0
            && self.written.load(Ordering::SeqCst) == written;
        still.then_some((count, total))
    }

    /// A reader that will report the sleeps recorded from now on. Its
    /// start is a count and total read as one, so a sleep being recorded
    /// as it is made is either before it or reported by it, never lost.
    /// Waits out a recording under way (not for real-time threads).
    pub fn cursor(&'static self) -> SleepCursor {
        let (count, total) = loop {
            if let Some(read) = self.snapshot() {
                break read;
            }
            std::thread::yield_now();
        };
        SleepCursor {
            monitor: self,
            count,
            total,
        }
    }

    /// For tests only, behind the `test-hooks` feature, not a stable
    /// interface: as if another thread were recording a sleep from now
    /// (`on`) until called again with `on` false.
    #[cfg(any(test, feature = "test-hooks"))]
    #[doc(hidden)]
    pub fn recording_for_test(&self, on: bool) {
        if on {
            self.writing.fetch_add(1, Ordering::SeqCst);
        } else {
            self.writing.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// For tests only, behind the `test-hooks` feature, not a stable
    /// interface: every reading from now on is `slept_ns` higher, as if
    /// the machine had slept that long.
    #[cfg(any(test, feature = "test-hooks"))]
    #[doc(hidden)]
    pub fn fake_sleep_for_test(&self, slept_ns: i64) {
        self.fake.fetch_add(slept_ns, Ordering::SeqCst);
    }
}

/// One reader's place in a [`SleepMonitor`].
#[derive(Debug, Clone, Copy)]
pub struct SleepCursor {
    monitor: &'static SleepMonitor,
    count: u64,
    total: i64,
}

impl SleepCursor {
    /// Polls the monitor; when it has recorded sleeps this cursor has not
    /// reported, says how long they were together. Safe on a real-time
    /// thread.
    ///
    /// While a sleep is being recorded by another thread (a few atomic
    /// operations) it reports nothing and does not move on: the next call
    /// reports it, so [`SleepCursor::seen`] never runs ahead of what was
    /// reported.
    pub fn check(&mut self) -> Option<i64> {
        if self.monitor.poll() == self.count {
            return None;
        }
        let (count, total) = self.monitor.snapshot()?;
        if count == self.count {
            return None;
        }
        let slept = total.saturating_sub(self.total);
        self.count = count;
        self.total = total;
        Some(slept)
    }

    /// Whether a sleep is being recorded at this moment, by another thread
    /// (a few atomic operations): [`SleepCursor::check`] then reports
    /// nothing yet, and the next call reports it. What is about to act on
    /// the time should take this as a sign of a sleep and hold for this
    /// call. Safe on a real-time thread.
    pub fn recording(&self) -> bool {
        self.monitor.writing.load(Ordering::SeqCst) != 0
    }

    /// The monitor's count of sleeps up to which this cursor has reported.
    pub fn seen(&self) -> u64 {
        self.count
    }

    /// The monitor this cursor reads.
    pub fn monitor(&self) -> &'static SleepMonitor {
        self.monitor
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: i64 = 1_000_000;
    const S: i64 = 1_000_000_000;

    #[test]
    fn the_first_reading_only_sets_the_start() {
        let mut watch = SleepWatch::new();
        // Hours slept before this process started are none of its business.
        assert_eq!(watch.observe(9 * 3600 * S), None);
        assert_eq!(watch.observe(9 * 3600 * S), None);
    }

    #[test]
    fn reading_jitter_and_small_growth_never_fire() {
        let mut watch = SleepWatch::new();
        let base = 1_000 * S;
        watch.observe(base);
        // A reading off by up to a millisecond either way, a million times.
        let mut x = 12_345u64;
        for _ in 0..1_000_000 {
            x = x.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            let jitter = (x >> 33) as i64 % (2 * MS) - MS;
            assert_eq!(watch.observe(base + jitter), None);
        }
        // Up to the threshold itself is not a sleep (counted from the
        // lowest reading, which the jitter took a millisecond down).
        assert_eq!(watch.observe(base - MS + SLEEP_THRESHOLD_NS), None);
    }

    #[test]
    fn a_sleep_is_reported_once_with_its_length() {
        let mut watch = SleepWatch::new();
        watch.observe(5 * S);
        assert_eq!(watch.observe(5 * S + 276 * S), Some(276 * S));
        for _ in 0..100 {
            assert_eq!(watch.observe(5 * S + 276 * S), None);
        }
    }

    #[test]
    fn a_second_sleep_after_a_report_is_its_own() {
        let mut watch = SleepWatch::new();
        watch.observe(0);
        assert_eq!(watch.observe(276 * S), Some(276 * S));
        // Slept again before anything was done about the first.
        assert_eq!(watch.observe(276 * S + 3 * S), Some(3 * S));
        assert_eq!(watch.observe(276 * S + 3 * S + MS), None);
    }

    #[test]
    fn short_sleeps_add_up_until_they_pass_the_threshold() {
        let mut watch = SleepWatch::new();
        watch.observe(0);
        assert_eq!(watch.observe(30 * MS), None);
        assert_eq!(watch.observe(60 * MS), Some(60 * MS));
        assert_eq!(watch.observe(90 * MS), None);
    }

    #[test]
    fn a_reading_that_goes_back_a_little_moves_the_start_and_reports_nothing() {
        let mut watch = SleepWatch::new();
        watch.observe(10 * S);
        assert_eq!(watch.observe(10 * S - 2 * MS), None);
        // Measured from the lower start.
        assert_eq!(watch.observe(10 * S - 2 * MS + 60 * MS), Some(60 * MS));
        // One a sleep below is ignored: the start stays.
        assert_eq!(watch.observe(5 * S), None);
        assert_eq!(watch.observe(10 * S + 60 * MS), None);
    }

    #[test]
    fn extreme_readings_do_not_overflow() {
        let mut watch = SleepWatch::new();
        watch.observe(i64::MIN);
        assert_eq!(watch.observe(i64::MAX), Some(i64::MAX));
        assert_eq!(watch.observe(i64::MAX), None);
        assert_eq!(watch.observe(i64::MIN), None);
    }

    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "ios"))]
    #[test]
    fn the_system_reading_is_steady_while_awake() {
        // This machine does not sleep during the test (it would have to be
        // suspended by hand), so no sleep may be reported, and the reading
        // may move only by jitter, of either sign. A reading is the
        // through-sleep clock less the midpoint of two local readings that
        // bracket it, so on a machine that never slept it can come out a
        // little below zero (-55 ns was seen on a CI runner): the library
        // absorbs any move smaller than SLEEP_THRESHOLD_NS, up or down
        // (`SleepWatch::observe`), and that is the bound held here.
        let first = slept_ns().expect("readable here");
        assert!(first > -SLEEP_THRESHOLD_NS, "{first}");
        let mut watch = SleepWatch::new();
        for _ in 0..100_000 {
            assert_eq!(watch.check(), None);
        }
        let last = slept_ns().unwrap();
        assert!(
            (last - first).abs() < SLEEP_THRESHOLD_NS,
            "{first} then {last}"
        );
        let (a, b) = (through_sleep_ns(), through_sleep_ns());
        assert!(b > a - SLEEP_THRESHOLD_NS, "{a} then {b}");
    }

    std::thread_local! {
        static BETWEEN: std::cell::RefCell<Option<Box<dyn FnMut()>>> =
            const { std::cell::RefCell::new(None) };
    }

    /// Called by `record` after it moved the baseline, before it counts
    /// the sleep: what a reader sees there.
    pub(super) fn between_swap_and_count() {
        // Taken out first: the reader's own poll records too.
        if let Some(mut f) = BETWEEN.with(|hook| hook.borrow_mut().take()) {
            f();
        }
    }

    #[test]
    fn a_reader_between_the_swap_and_the_count_is_told_a_sleep_is_being_recorded() {
        // The sleep reviewer's case: one thread has moved the baseline to
        // its reading after a sleep and is about to count it; another
        // reads now. Its reading is no growth against the moved baseline,
        // and the count is the old one: without a sign it would go on as
        // if awake, and a stale packet could leave.
        // Near the system's own reading, which the reader's poll takes.
        let monitor = private_monitor();
        let base = slept_ns().unwrap_or(0);
        monitor.record(base);
        let reader = monitor.cursor();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(None));
        {
            let seen = seen.clone();
            BETWEEN.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move || {
                    let mut reader = reader;
                    let checked = reader.check();
                    *seen.lock().unwrap() = Some((checked, reader.recording()));
                }))
            });
        }
        monitor.record(base + 276 * S);
        assert_eq!(*seen.lock().unwrap(), Some((None, true)));
        // Once counted, the reader is told it, and nothing is under way.
        let mut reader = reader;
        assert_eq!(reader.check(), Some(276 * S));
        assert!(!reader.recording());
        // A swap that is lost leaves nothing raised.
        assert_eq!(monitor.writing.load(Ordering::SeqCst), 0);
    }

    fn private_monitor() -> &'static SleepMonitor {
        Box::leak(Box::new(SleepMonitor::new()))
    }

    #[test]
    fn readers_of_one_monitor_agree_however_their_reads_fall() {
        // The sequence a review found two watches disagreeing on: a service
        // reads first, a stream starts after a 30 ms sleep, a second 30 ms
        // sleep is seen by the service only, then a 25 ms one.
        let monitor = private_monitor();
        let mut service = monitor.cursor();
        assert_eq!(service.check(), None);
        monitor.fake_sleep_for_test(30 * MS);
        let mut stream = monitor.cursor();
        monitor.fake_sleep_for_test(30 * MS);
        let by_service = service.check().expect("60 ms since the start");
        assert!((by_service - 60 * MS).abs() < MS, "{by_service}");
        monitor.fake_sleep_for_test(25 * MS);
        // The stream sees the same sleep, once, and nothing for the 25 ms.
        let by_stream = stream.check().expect("the same sleep");
        assert!((by_stream - 60 * MS).abs() < MS, "{by_stream}");
        assert_eq!((service.check(), stream.check()), (None, None));
        assert_eq!((service.seen(), stream.seen(), monitor.sleeps()), (1, 1, 1));
    }

    #[test]
    fn a_reading_taken_before_a_sleep_and_recorded_after_it_is_ignored() {
        // A thread reads, is frozen before it looks at the baseline, and
        // meanwhile another reads after the machine slept and records the
        // sleep. The first one's reading is then a whole sleep below the
        // baseline: stale, not a new start. Were the baseline moved back to
        // it, the next reading would record the same sleep again (a review
        // found 2 sleeps, 552 s, for one of 276 s).
        // Readings injected by hand: no poll, which would read the system.
        let monitor = private_monitor();
        let before = 1_000 * S;
        monitor.record(before);
        let stale = before + 3 * MS; // read, then frozen
        monitor.record(before + 276 * S); // another thread, after the wake
        monitor.record(stale); // the frozen one goes on
        monitor.record(before + 276 * S + MS); // the next reader
        assert_eq!(monitor.snapshot(), Some((1, 276 * S)));
        // A small dip (a reading torn by preemption) still moves the start
        // down, as with a watch, and a later sleep counts from there.
        monitor.record(before + 276 * S - 2 * MS);
        monitor.record(before + 276 * S - 2 * MS + 60 * MS);
        assert_eq!(monitor.snapshot(), Some((2, 276 * S + 60 * MS)));
    }

    #[test]
    fn a_count_and_total_are_read_together_or_not_at_all() {
        // A record half written (its total added, its count not yet, as
        // between the two writes of `record`) is never read as a whole.
        let monitor = private_monitor();
        monitor.writing.fetch_add(1, Ordering::SeqCst);
        monitor.total.fetch_add(276 * S, Ordering::SeqCst);
        assert_eq!(monitor.snapshot(), None);
        monitor.count.fetch_add(1, Ordering::SeqCst);
        monitor.written.fetch_add(1, Ordering::SeqCst);
        monitor.writing.fetch_sub(1, Ordering::SeqCst);
        assert_eq!(monitor.snapshot(), Some((1, 276 * S)));
    }

    #[test]
    fn many_threads_record_one_sleep_once() {
        let monitor = private_monitor();
        monitor.poll();
        monitor.fake_sleep_for_test(276 * S);
        let threads: Vec<_> = (0..8)
            .map(|_| {
                std::thread::spawn(move || {
                    let mut cursor = SleepCursor {
                        monitor,
                        count: 0,
                        total: 0,
                    };
                    (0..1_000)
                        .filter_map(|_| cursor.check())
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        for thread in threads {
            let seen = thread.join().unwrap();
            assert_eq!(seen.len(), 1, "{seen:?}");
            assert!((seen[0] - 276 * S).abs() < MS);
        }
        assert_eq!(monitor.sleeps(), 1);
    }
}
