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
    first_in_first_out(PRIORITY)
}

/// The priority of the threads that send, play and keep the clock.
#[cfg(any(target_os = "linux", target_os = "android"))]
const PRIORITY: i32 = 50;
/// That of [`promote_current_thread_below`]: above every ordinary thread.
#[cfg(any(target_os = "linux", target_os = "android"))]
const PRIORITY_BELOW: i32 = 40;

#[cfg(any(target_os = "linux", target_os = "android"))]
fn first_in_first_out(priority: i32) -> bool {
    // SAFETY: `sched_param` is plain integers, so all-zero is a valid value
    // (musl's has more fields than glibc's, so a struct literal would not
    // compile there); sets the scheduling class of the calling thread only.
    unsafe {
        let mut param: libc::sched_param = std::mem::zeroed();
        param.sched_priority = priority;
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

/// [`promote_current_thread`] for work that gives way to the threads
/// promoted by that: on Linux and Android they interrupt it, where two of
/// one priority would wait for each other. Elsewhere it is the same.
pub fn promote_current_thread_below(period_ns: u64, busy_ns: u64) -> bool {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        let _ = (period_ns, busy_ns);
        first_in_first_out(PRIORITY_BELOW)
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    promote_current_thread(period_ns, busy_ns)
}

/// The calling thread's number, by which another may watch over it.
/// For the workspace's own crates: not part of the API.
#[cfg(target_os = "linux")]
#[doc(hidden)]
pub fn current_thread_id() -> i32 {
    // SAFETY: takes nothing and cannot fail.
    unsafe { libc::gettid() }
}

/// The processor time thread `id` of this process has used, in
/// nanoseconds; `None` once it has ended. Not part of the API.
#[cfg(target_os = "linux")]
#[doc(hidden)]
pub fn thread_cpu_ns(id: i32) -> Option<u64> {
    // A thread's own clock, as pthread_getcpuclockid makes it from the
    // number (the kernel's MAKE_THREAD_CPUCLOCK: per thread, scheduler's
    // time), which is refused for a thread of another process.
    let clock = (!id << 3) | 6;
    // SAFETY: `timespec` is plain integers, which the call fills in.
    let time = unsafe {
        let mut time: libc::timespec = std::mem::zeroed();
        if libc::clock_gettime(clock, &mut time) != 0 {
            return None;
        }
        time
    };
    (time.tv_sec as u64)
        .checked_mul(1_000_000_000)?
        .checked_add(time.tv_nsec as u64)
}

/// Gives thread `id` of this process its ordinary priority back, if
/// [`promote_current_thread_below`] raised it. Not part of the API.
#[cfg(target_os = "linux")]
#[doc(hidden)]
pub fn demote_thread(id: i32) -> bool {
    if thread_cpu_ns(id).is_none() {
        return false;
    }
    // The kernel's sched_param is one integer. Its calls are made directly:
    // musl's functions of these names only refuse.
    let mut priority: libc::c_int = 0;
    let ordinary: libc::c_int = 0;
    // SAFETY: each call is given a pointer to one integer that lives past it.
    unsafe {
        libc::syscall(libc::SYS_sched_getscheduler, id) == libc::SCHED_FIFO as libc::c_long
            && libc::syscall(libc::SYS_sched_getparam, id, &mut priority) == 0
            && priority == PRIORITY_BELOW
            && libc::syscall(
                libc::SYS_sched_setscheduler,
                id,
                libc::SCHED_OTHER,
                &ordinary,
            ) == 0
    }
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

    /// Another thread can see what one uses, and put it back.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_thread_can_be_put_back_by_another() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Duration;
        static STOP: AtomicBool = AtomicBool::new(false);
        let (tell, told) = std::sync::mpsc::channel();
        let busy = std::thread::spawn(move || {
            let promoted = promote_current_thread_below(1_000_000, 100_000);
            tell.send((current_thread_id(), promoted)).unwrap();
            while !STOP.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(1));
            }
            unsafe { libc::sched_getscheduler(0) }
        });
        let (id, promoted) = told.recv().unwrap();
        let before = thread_cpu_ns(id).unwrap();
        std::thread::sleep(Duration::from_millis(50));
        assert!(thread_cpu_ns(id).unwrap() >= before);
        assert_eq!(demote_thread(id), promoted);
        // Not twice, and not one it did not raise, nor another process's.
        assert!(!demote_thread(id));
        assert!(!demote_thread(current_thread_id()));
        assert_eq!(thread_cpu_ns(1), None);
        STOP.store(true, Ordering::Relaxed);
        #[cfg(not(target_env = "musl"))]
        assert_eq!(busy.join().unwrap(), libc::SCHED_OTHER);
        #[cfg(target_env = "musl")]
        busy.join().unwrap();
    }
}
