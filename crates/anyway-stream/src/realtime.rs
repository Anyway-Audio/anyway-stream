// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Real-time scheduling for the threads that keep time.
//!
//! An ordinary thread asked to sleep one millisecond may be woken several
//! milliseconds late. Packet pacing and PTP timestamps both need better.

/// Asks the system to schedule the calling thread as real-time work that
/// recurs every `period_ns` and needs about `busy_ns` of processor time each
/// period. Returns whether the system agreed; failure is safe to ignore.
#[cfg(any(target_os = "macos", target_os = "ios"))]
pub fn promote_current_thread(period_ns: u64, busy_ns: u64) -> bool {
    // The Mach time-constraint policy, declared here because the `libc`
    // crate has deprecated its copies of these.
    #[repr(C)]
    struct Timebase {
        numer: u32,
        denom: u32,
    }
    #[repr(C)]
    struct TimeConstraint {
        period: u32,
        computation: u32,
        constraint: u32,
        preemptible: u32,
    }
    const THREAD_TIME_CONSTRAINT_POLICY: u32 = 2;
    const THREAD_TIME_CONSTRAINT_POLICY_COUNT: u32 = 4;
    extern "C" {
        fn mach_timebase_info(info: *mut Timebase) -> i32;
        fn pthread_self() -> usize;
        fn pthread_mach_thread_np(thread: usize) -> u32;
        fn thread_policy_set(
            thread: u32,
            flavor: u32,
            policy: *mut TimeConstraint,
            count: u32,
        ) -> i32;
    }
    // SAFETY: plain Mach calls on the calling thread with a correctly sized
    // policy structure; nothing is retained after they return.
    unsafe {
        let mut timebase = Timebase { numer: 0, denom: 0 };
        if mach_timebase_info(&mut timebase) != 0 || timebase.numer == 0 {
            return false;
        }
        let ticks = |ns: u64| (ns * timebase.denom as u64 / timebase.numer as u64) as u32;
        let mut policy = TimeConstraint {
            period: ticks(period_ns),
            computation: ticks(busy_ns),
            constraint: ticks(busy_ns.max(period_ns / 2)),
            preemptible: 1,
        };
        thread_policy_set(
            pthread_mach_thread_np(pthread_self()),
            THREAD_TIME_CONSTRAINT_POLICY,
            &mut policy,
            THREAD_TIME_CONSTRAINT_POLICY_COUNT,
        ) == 0
    }
}

/// Linux and Android: the first real-time priority band, which needs
/// `CAP_SYS_NICE` or an rtprio limit. An ordinary Android app is refused
/// (false), as an unprivileged Linux program is; a system build or a
/// device's own image can grant it.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub fn promote_current_thread(_period_ns: u64, _busy_ns: u64) -> bool {
    // SAFETY: `sched_param` is plain integers, so all-zero is a valid value
    // (musl's has more fields than glibc's, so a struct literal would not
    // compile there); sets the scheduling class of the calling thread only.
    unsafe {
        let mut param: libc::sched_param = std::mem::zeroed();
        param.sched_priority = 50;
        libc::pthread_setschedparam(libc::pthread_self(), libc::SCHED_FIFO, &param) == 0
    }
}

/// Windows: the MMCSS "Pro Audio" task, left when the thread ends.
/// UNTESTED ON A REAL MACHINE.
#[cfg(windows)]
pub fn promote_current_thread(_period_ns: u64, _busy_ns: u64) -> bool {
    crate::windows::mmcss::join_pro_audio()
}

/// Elsewhere: not asked, so false.
#[cfg(not(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "linux",
    target_os = "android",
    windows
)))]
pub fn promote_current_thread(_period_ns: u64, _busy_ns: u64) -> bool {
    false
}

/// Gives the calling thread its ordinary priority back after
/// [`promote_current_thread`]. Returns whether that was done: on Linux and
/// Android only.
pub fn demote_current_thread() -> bool {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    // SAFETY: as in `promote_current_thread`: the calling thread's own
    // scheduling class, from a zeroed `sched_param`.
    unsafe {
        let param: libc::sched_param = std::mem::zeroed();
        libc::pthread_setschedparam(libc::pthread_self(), libc::SCHED_OTHER, &param) == 0
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    false
}

/// What a thread has used since it began (see [`current_thread_use`]).
#[non_exhaustive]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ThreadUse {
    /// Processor time, in nanoseconds.
    pub cpu_ns: u64,
    /// Times it gave the processor up to wait for something. One that only
    /// polls what is always ready never does.
    pub waits: u64,
}

impl ThreadUse {
    /// A thread's use.
    pub fn new(cpu_ns: u64, waits: u64) -> ThreadUse {
        ThreadUse { cpu_ns, waits }
    }
}

/// What the calling thread has used so far: whether it may be made
/// real-time without taking a processor for itself. Neither waits nor asks
/// for memory. `None` where it cannot be told (all but Linux and Android).
pub fn current_thread_use() -> Option<ThreadUse> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        // SAFETY: `rusage` is plain integers, which the call fills in for the
        // calling thread.
        let used = unsafe {
            let mut used: libc::rusage = std::mem::zeroed();
            if libc::getrusage(libc::RUSAGE_THREAD, &mut used) != 0 {
                return None;
            }
            used
        };
        let ns = |time: libc::timeval| {
            (time.tv_sec as u64)
                .saturating_mul(1_000_000_000)
                .saturating_add(time.tv_usec as u64 * 1_000)
        };
        Some(ThreadUse {
            cpu_ns: ns(used.ru_utime).saturating_add(ns(used.ru_stime)),
            waits: used.ru_nvcsw as u64,
        })
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    None
}

#[cfg(all(test, any(target_os = "linux", target_os = "android")))]
mod tests {
    use super::*;

    #[test]
    fn a_thread_that_waits_is_told_from_one_that_does_not() {
        let before = current_thread_use().unwrap();
        for _ in 0..5 {
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        let slept = current_thread_use().unwrap();
        assert!(slept.waits >= before.waits + 5, "{before:?} {slept:?}");
        while current_thread_use().unwrap().cpu_ns < slept.cpu_ns + 5_000_000 {}
        assert_eq!(current_thread_use().unwrap().waits, slept.waits);
    }

    #[test]
    fn ordinary_priority_can_always_be_had_back() {
        let policy = || unsafe { libc::sched_getscheduler(0) };
        let promoted = promote_current_thread(1_000_000, 100_000);
        assert_eq!(policy() == libc::SCHED_FIFO, promoted);
        assert!(demote_current_thread());
        assert_eq!(policy(), libc::SCHED_OTHER);
    }
}
