// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Noticing that the machine slept.
//!
//! Paradiso times everything on [`crate::net::local_now_ns`], a clock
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
//! [`SleepWatch`] says when that grew.
//!
//! - **Linux**: `CLOCK_BOOTTIME` less `CLOCK_MONOTONIC`. clock_gettime(2):
//!   `CLOCK_MONOTONIC` "does not count time that the system is
//!   suspended", and `CLOCK_BOOTTIME` is "identical to CLOCK_MONOTONIC,
//!   except that it also includes any time that the system is suspended".
//!   Both take the same frequency adjustments (NTP's slewing), so their
//!   difference changes only when the kernel adds the time a suspend took.
//! - **macOS**: `CLOCK_MONOTONIC_RAW` less `CLOCK_UPTIME_RAW`. Apple's
//!   documentation of `mach_continuous_time`: "a clock that increments
//!   monotonically in tick units ..., including while the system is
//!   asleep", and "Prefer to use the equivalent
//!   clock_gettime_nsec_np(CLOCK_MONOTONIC_RAW)"; of `mach_absolute_time`:
//!   "this clock does not increment while the system is asleep", the
//!   equivalent being `CLOCK_UPTIME_RAW`, which is the local clock there.
//!   Neither is adjusted by NTP. **UNVERIFIED on a Mac**: it builds and
//!   passes clippy for macOS, but has not been run there, asleep or awake.
//! - **Elsewhere**: no reading ([`slept_ns`] gives `None`), so no sleep is
//!   ever reported, and Paradiso behaves there as it did before.
//!
//! What it cannot see: a virtual machine paused by its host, or a process
//! stopped (`SIGSTOP`, a debugger), where neither clock of the pair moves
//! apart. That is no worse than before.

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
/// report costs a relock (about a second without a time).
pub const SLEEP_THRESHOLD_NS: i64 = 50_000_000;

/// A bracket of the local clock tighter than this is taken at once.
const TIGHT_BRACKET_NS: i64 = 1_000_000;

/// How long this machine has slept since it booted, in nanoseconds, as
/// far as it can be told: the through-sleep clock less the local one (see
/// the module's notes). Only its growth means anything. `None` where it
/// cannot be read (any system but Linux and macOS).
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

#[cfg(any(target_os = "linux", target_os = "macos"))]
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
#[cfg(target_os = "linux")]
fn read_pair() -> Option<(i64, i64, i64)> {
    let before = read(libc::CLOCK_MONOTONIC);
    let through = read(libc::CLOCK_BOOTTIME);
    let after = read(libc::CLOCK_MONOTONIC);
    Some((before, through, after))
}

/// The local clock, the through-sleep clock, the local clock again.
/// UNVERIFIED: not run on a Mac.
#[cfg(target_os = "macos")]
fn read_pair() -> Option<(i64, i64, i64)> {
    let before = read(libc::CLOCK_UPTIME_RAW);
    let through = read(libc::CLOCK_MONOTONIC_RAW);
    let after = read(libc::CLOCK_UPTIME_RAW);
    Some((before, through, after))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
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
/// once they pass it. A reading below the last (which the system clocks
/// never give, but a reading torn by preemption can) moves the start down
/// and reports nothing.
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
        let Some(last) = self.last else {
            self.last = Some(slept_ns);
            return None;
        };
        let grown = slept_ns.saturating_sub(last);
        if grown > SLEEP_THRESHOLD_NS {
            self.last = Some(slept_ns);
            Some(grown)
        } else {
            if grown < 0 {
                self.last = Some(slept_ns);
            }
            None
        }
    }

    /// [`SleepWatch::observe`] of [`slept_ns`] now; never reports where
    /// that cannot be read. Safe on a real-time thread (see [`slept_ns`]).
    pub fn check(&mut self) -> Option<i64> {
        self.observe(slept_ns()?)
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
    fn a_reading_that_goes_back_moves_the_start_and_reports_nothing() {
        let mut watch = SleepWatch::new();
        watch.observe(10 * S);
        assert_eq!(watch.observe(9 * S), None);
        // Measured from the lower start.
        assert_eq!(watch.observe(9 * S + 60 * MS), Some(60 * MS));
    }

    #[test]
    fn extreme_readings_do_not_overflow() {
        let mut watch = SleepWatch::new();
        watch.observe(i64::MIN);
        assert_eq!(watch.observe(i64::MAX), Some(i64::MAX));
        assert_eq!(watch.observe(i64::MAX), None);
        assert_eq!(watch.observe(i64::MIN), None);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn the_system_reading_is_steady_while_awake() {
        // This machine does not sleep during the test (it would have to be
        // suspended by hand), so the reading must not move past jitter.
        let first = slept_ns().expect("readable here");
        assert!(first >= 0, "{first}");
        let mut watch = SleepWatch::new();
        for _ in 0..100_000 {
            assert_eq!(watch.check(), None);
        }
        let last = slept_ns().unwrap();
        assert!((last - first).abs() < MS, "{first} then {last}");
        let (a, b) = (through_sleep_ns(), through_sleep_ns());
        assert!(b >= a - MS);
    }
}
