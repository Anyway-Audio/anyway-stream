// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Windows's two interrupt-time clocks: the local clock, which stops
//! while the machine sleeps, and the one that runs on through sleep,
//! which [`crate::sleep`] reads beside it. They mirror Linux's
//! `CLOCK_MONOTONIC` and `CLOCK_BOOTTIME`.
//!
//! - **Unbiased interrupt time** (`QueryUnbiasedInterruptTimePrecise`,
//!   Windows 10 and later, in 100 ns units). Microsoft's page: "The
//!   unbiased interrupt-time count does not include time the system spends
//!   in sleep or hibernation." The local clock.
//! - **Interrupt time** (`QueryInterruptTimePrecise`, the same units and
//!   systems): the same count with the time asleep left in. The page of
//!   `QueryUnbiasedInterruptTime` says so only by contrast with the
//!   unbiased count. The through-sleep clock.
//!
//! Neither is adjusted by Windows Time, so their difference changes only
//! when the machine sleeps, as on Linux. Not `std::time::Instant`: on
//! Windows that is `QueryPerformanceCounter`, which Microsoft documents as
//! counting time in standby and hibernation.
//!
//! UNTESTED ON A REAL MACHINE: built and linted for Windows, and its tests
//! run on CI's Windows runner, which does not sleep. Whether Modern Standby
//! (S0 low-power idle) counts as sleep for the unbiased count, so whether
//! a laptop's lid closed is ever seen, is unknown until a laptop is tried.

use windows_sys::Win32::System::WindowsProgramming::{
    QueryInterruptTimePrecise, QueryUnbiasedInterruptTimePrecise,
};

/// A count in 100 ns units, in nanoseconds; held at `i64::MAX` (some 292
/// years) rather than wrapped.
fn from_hundred_ns(count: u64) -> i64 {
    i64::try_from(count).unwrap_or(i64::MAX).saturating_mul(100)
}

/// This machine's monotonic clock, in nanoseconds since it booted, less
/// the time it slept: unbiased interrupt time
/// (`QueryUnbiasedInterruptTimePrecise`), which stops while the machine
/// sleeps, as the library's local clock does on every system (see
/// [`crate::sleep`]). Only differences mean anything. Its resolution is
/// that of the performance counter it is read through.
///
/// UNTESTED ON A REAL MACHINE (see this module's notes).
pub fn local_now_ns() -> i64 {
    let mut count = 0u64;
    // SAFETY: writes one u64 through a pointer to a local; the function
    // exists on every Windows Rust supports (10 and later).
    unsafe { QueryUnbiasedInterruptTimePrecise(&mut count) };
    from_hundred_ns(count)
}

/// Interrupt time in nanoseconds since boot, sleep included.
fn through_sleep_ns() -> i64 {
    let mut count = 0u64;
    // SAFETY: as in `local_now_ns`.
    unsafe { QueryInterruptTimePrecise(&mut count) };
    from_hundred_ns(count)
}

/// The local clock, the through-sleep clock, the local clock again, for
/// [`crate::sleep::slept_ns`].
pub(crate) fn read_pair() -> Option<(i64, i64, i64)> {
    let before = local_now_ns();
    let through = through_sleep_ns();
    let after = local_now_ns();
    Some((before, through, after))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn counts_of_100_ns_are_nanoseconds_held_at_the_top() {
        assert_eq!(from_hundred_ns(0), 0);
        assert_eq!(from_hundred_ns(7), 700);
        assert_eq!(from_hundred_ns(u64::MAX), i64::MAX);
        assert_eq!(from_hundred_ns(i64::MAX as u64 / 10), i64::MAX);
    }

    #[test]
    fn the_local_clock_is_the_unbiased_count_as_the_system_reads_it() {
        let read = || {
            let mut count = 0u64;
            // SAFETY: writes one u64.
            unsafe { QueryUnbiasedInterruptTimePrecise(&mut count) };
            count as i64 * 100
        };
        let before = read();
        let local = local_now_ns();
        let after = read();
        assert!(
            before <= local && local <= after,
            "{before} {local} {after}"
        );
        assert!(local > 0);
    }

    #[test]
    fn the_local_clock_moves_with_a_wait() {
        let before = local_now_ns();
        std::thread::sleep(Duration::from_millis(50));
        let waited = local_now_ns() - before;
        assert!(
            (40_000_000..5_000_000_000).contains(&waited),
            "{waited} ns for a 50 ms wait"
        );
    }

    /// The through-sleep clock is the local one plus the time slept since
    /// boot, never less; read between two local readings, it is at least
    /// the first.
    #[test]
    fn the_through_sleep_clock_is_never_behind_the_local_one() {
        for _ in 0..1000 {
            let (before, through, after) = read_pair().unwrap();
            assert!(before <= after, "{before} {after}");
            assert!(through >= before, "{before} {through}");
        }
        // Near 0 on a runner that never slept: a reading's error is half
        // its bracket, either way.
        let slept = crate::sleep::slept_ns().expect("readable on Windows");
        eprintln!("slept since boot, as read: {slept} ns");
    }
}
