// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Short waits on Windows. `std::thread::sleep` there is documented as
//! the `Sleep` call, whose resolution is the system timer's (about
//! 15.6 ms unless a process asks for finer): a 1 ms wait between packets
//! can take 15 ms or more. A waitable timer made with
//! `CREATE_WAITABLE_TIMER_HIGH_RESOLUTION` (Windows 10 1803 and later) is
//! for waits where "short expiration delays on the order of a few
//! milliseconds are unacceptable" (Microsoft's page on
//! `CreateWaitableTimerExW`). One per thread, made at its first wait;
//! where it cannot be made, `std::thread::sleep` as before.
//!
//! UNTESTED ON A REAL MACHINE: built, linted and unit-tested on CI's
//! Windows runner only.

use std::time::Duration;

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows_sys::Win32::System::Threading::{
    CreateWaitableTimerExW, SetWaitableTimer, WaitForSingleObject,
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, INFINITE, TIMER_ALL_ACCESS,
};

/// A high-resolution waitable timer of the calling thread's.
struct Timer(HANDLE);

impl Timer {
    fn new() -> Option<Timer> {
        // SAFETY: no attributes and no name (both may be null); the
        // returned handle is owned by the Timer and closed once.
        let handle = unsafe {
            CreateWaitableTimerExW(
                std::ptr::null(),
                std::ptr::null(),
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS,
            )
        };
        (!handle.is_null()).then_some(Timer(handle))
    }

    /// Waits `ns`; false if the timer could not be set or waited on.
    fn wait(&self, ns: u64) -> bool {
        let due = relative_due(ns);
        // SAFETY: the handle is this thread's open timer; `due` lives
        // across the call; no completion routine.
        let set = unsafe { SetWaitableTimer(self.0, &due, 0, None, std::ptr::null(), 0) };
        // SAFETY: as above; waits on the timer just set.
        set != 0 && unsafe { WaitForSingleObject(self.0, INFINITE) } == WAIT_OBJECT_0
    }
}

impl Drop for Timer {
    fn drop(&mut self) {
        // SAFETY: the handle was made by CreateWaitableTimerExW and is
        // closed once, here.
        unsafe { CloseHandle(self.0) };
    }
}

/// A due time `ns` from now as SetWaitableTimer takes it: negative for
/// relative, in 100 ns units, rounded up, at least one unit.
fn relative_due(ns: u64) -> i64 {
    -(i64::try_from(ns.div_ceil(100)).unwrap_or(i64::MAX).max(1))
}

std::thread_local! {
    static TIMER: Option<Timer> = Timer::new();
}

/// Waits about `ns` nanoseconds, finer than `std::thread::sleep` does on
/// Windows.
pub(crate) fn sleep_ns(ns: u64) {
    let waited = TIMER.with(|timer| timer.as_ref().is_some_and(|timer| timer.wait(ns)));
    if !waited {
        std::thread::sleep(Duration::from_nanos(ns));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_due_time_is_relative_in_100_ns_units_rounded_up() {
        assert_eq!(relative_due(0), -1);
        assert_eq!(relative_due(1), -1);
        assert_eq!(relative_due(100), -1);
        assert_eq!(relative_due(101), -2);
        assert_eq!(relative_due(1_000_000), -10_000);
    }

    /// A millisecond's wait, 20 times: the median is well under the
    /// system timer's 15.6 ms. Printed, for the runner's log.
    #[test]
    fn a_millisecond_wait_takes_about_a_millisecond() {
        assert!(
            TIMER.with(|timer| timer.is_some()),
            "no high-resolution timer"
        );
        let mut took: Vec<i64> = (0..20)
            .map(|_| {
                let before = crate::net::local_now_ns();
                sleep_ns(1_000_000);
                crate::net::local_now_ns() - before
            })
            .collect();
        took.sort_unstable();
        let median = took[took.len() / 2];
        eprintln!("1 ms waits took (ns, sorted): {took:?}");
        assert!(took[0] >= 900_000, "{took:?}");
        assert!(median < 5_000_000, "{took:?}");
    }
}
