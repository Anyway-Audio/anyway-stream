// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! When a PTP event message left, where the network card does not say:
//! the kernel's software stamp, taken as the driver is handed the packet
//! (`SOF_TIMESTAMPING_TX_SOFTWARE`, read back from the socket's error
//! queue), and, only where the kernel or the driver gives none, the middle
//! of the send call.
//!
//! The middle is a guess: the packet left somewhere in the call, and much
//! of what follows (the packet's way back in over loopback, the receiver
//! woken on this processor) is in the call too. A call that ends 16 µs
//! late put a peer's measured link delay 4 µs too low, below zero
//! (measured against ptp4l, 2026-12-22). So such stamps are counted, and
//! how far off they may be is stated ([`DepartureStamps`]).

use std::collections::VecDeque;
use std::io;
use std::net::UdpSocket;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

use crate::net::local_now_ns;

/// Sends whose uncertainty is remembered, for [`DepartureStamps::uncertainty_ns`].
const KEPT: usize = 64;

/// How event messages' departures were stamped, for
/// [`crate::ptp_service::PtpService::departure_stamps`]. More fields may
/// come.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct DepartureStamps {
    /// By the network card.
    pub card: u64,
    /// By the kernel in software, as the driver was handed the packet.
    pub kernel: u64,
    /// Taken as the middle of the send call, as nothing better came.
    pub middle: u64,
    /// The most a departure among the last 64 may be off for having been
    /// taken as the middle of its call: half the longest such call, ns.
    /// `None` when every one of them was stamped by the card or the
    /// kernel. The way from the driver to the wire is not in it.
    pub uncertainty_ns: Option<i64>,
    /// Delay_Reqs and Pdelay_Reqs whose measurement was dropped, as their
    /// stamp did not come where others' do.
    pub dropped: u64,
}

/// How a departure was timed, in software.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Departure {
    /// The kernel's stamp, on the local clock.
    Kernel(i64),
    /// No stamp: the packet left between these local times.
    Between(i64, i64),
    /// As [`Departure::Between`], but this driver does stamp and only this
    /// one is missing: a measurement that can be made again does without.
    Missed(i64, i64),
}

/// The numbering of an event socket's sends, and whether its driver stamps
/// them.
#[derive(Debug, Default)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
struct Queue {
    /// The kernel's number for the next datagram (`OPT_ID`).
    next: u32,
    /// Whether this driver has ever given a stamp.
    stamps: bool,
    /// Sends in a row whose stamp did not come.
    missed: u32,
    /// Not waited for until then (local time), after
    /// [`super::service::HEAL_AFTER`] such.
    retry_at_ns: Option<i64>,
}

/// The departures of a PTP service's event socket.
#[derive(Debug, Default)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) struct Departures {
    /// Whether the event socket asks the kernel for stamps itself (no
    /// card does; [`super::service::Hardware`] reads its own queue).
    asks: AtomicBool,
    queue: Mutex<Queue>,
    card: AtomicU64,
    kernel: AtomicU64,
    middle: AtomicU64,
    dropped: AtomicU64,
    /// Half of each of the last sends taken at their middle; `None` for
    /// one stamped.
    recent: Mutex<VecDeque<Option<i64>>>,
    /// For tests: how much later every send call ends.
    late_for_test: AtomicI64,
    /// For tests: as where the driver gives no stamp.
    unstamped_for_test: AtomicBool,
}

fn recover<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Departures {
    /// Asks the kernel to stamp what `event` sends, on Linux. Elsewhere,
    /// or where it refuses, sends are timed by their middle:
    ///
    /// - macOS documents receive timestamps only (`SO_TIMESTAMP`,
    ///   `SO_TIMESTAMP_MONOTONIC`): nothing for a departure.
    /// - Windows has `SIO_TIMESTAMPING` with `TIMESTAMPING_FLAG_TX`, each
    ///   send given an id (`SO_TIMESTAMP_ID`) and its stamp polled for
    ///   (`SIO_GET_TX_TIMESTAMP`), but only where the adapter's driver
    ///   supports it and it was turned on for the adapter. Not used yet.
    pub(crate) fn ask(&self, event: &UdpSocket) {
        #[cfg(target_os = "linux")]
        self.asks.store(
            super::linux::enable_timestamping(event, false).is_ok(),
            Ordering::Relaxed,
        );
        #[cfg(not(target_os = "linux"))]
        let _ = event;
    }

    /// Sends one datagram on the event socket with `send` and gives when it
    /// left. Every datagram on that socket goes through here, one at a
    /// time, as the kernel numbers them all.
    pub(crate) fn send(
        &self,
        socket: &UdpSocket,
        send: impl FnOnce() -> io::Result<usize>,
    ) -> io::Result<Departure> {
        let mut queue = recover(&self.queue);
        let (sent, before, after) = self.time(send);
        sent?;
        let key = queue.next;
        queue.next = queue.next.wrapping_add(1);
        Ok(match self.kernel_stamp(socket, &mut queue, key, before) {
            Some(left) => Departure::Kernel(left),
            // Among stamped ones: only until so many are missing that the
            // driver is taken to have stopped.
            None if queue.stamps && queue.retry_at_ns.is_none() => Departure::Missed(before, after),
            None => Departure::Between(before, after),
        })
    }

    /// As [`Departures::send`], to one client of many: the stamp is waited
    /// for no longer than `wait`, and one that does not come says nothing of
    /// the driver, as the client may be gone: what is sent to an address
    /// nobody answers for never leaves, and is never stamped.
    pub(crate) fn send_to_client(
        &self,
        socket: &UdpSocket,
        wait: std::time::Duration,
        send: impl FnOnce() -> io::Result<usize>,
    ) -> io::Result<Departure> {
        let mut queue = recover(&self.queue);
        let (sent, before, after) = self.time(send);
        sent?;
        let key = queue.next;
        queue.next = queue.next.wrapping_add(1);
        let (missed, retry) = (queue.missed, queue.retry_at_ns);
        let stamp = self.kernel_stamp_within(socket, &mut queue, key, before, Some(wait));
        if stamp.is_none() {
            (queue.missed, queue.retry_at_ns) = (missed, retry);
        }
        Ok(match stamp {
            Some(left) => Departure::Kernel(left),
            None if queue.stamps => Departure::Missed(before, after),
            None => Departure::Between(before, after),
        })
    }

    /// Runs `send` and gives its result with the local times just before
    /// and after.
    pub(crate) fn time<R>(&self, send: impl FnOnce() -> R) -> (R, i64, i64) {
        let before = local_now_ns();
        let result = send();
        let late = self.late_for_test.load(Ordering::Relaxed);
        if late > 0 {
            let until = local_now_ns().saturating_add(late);
            while local_now_ns() < until {
                std::hint::spin_loop();
            }
        }
        (result, before, local_now_ns())
    }

    fn kernel_stamp(
        &self,
        socket: &UdpSocket,
        queue: &mut Queue,
        key: u32,
        before_ns: i64,
    ) -> Option<i64> {
        self.kernel_stamp_within(socket, queue, key, before_ns, None)
    }

    /// The kernel's stamp of the send numbered `key`, waited for as long as
    /// this driver's have shown to need, and `most` if that is given.
    #[cfg(target_os = "linux")]
    fn kernel_stamp_within(
        &self,
        socket: &UdpSocket,
        queue: &mut Queue,
        key: u32,
        before_ns: i64,
        most: Option<std::time::Duration>,
    ) -> Option<i64> {
        if !self.asks.load(Ordering::Relaxed) {
            return None;
        }
        let waits = queue.retry_at_ns.is_none_or(|at| before_ns >= at);
        let timeout = match (waits, queue.stamps) {
            (false, _) => std::time::Duration::ZERO,
            (true, true) => super::service::TX_STAMP_TIMEOUT,
            // Most often the stamp is there when the call returns: a
            // driver not known to give any is not waited for long.
            (true, false) => super::service::KERNEL_STAMP_TIMEOUT,
        };
        let timeout = most.map_or(timeout, |most| timeout.min(most));
        let deadline = std::time::Instant::now() + timeout;
        let withheld = self.unstamped_for_test.load(Ordering::Relaxed);
        let found = loop {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            match super::linux::tx_stamp(socket, left) {
                Ok(Some(_)) if withheld => {}
                // A number behind this one's is an older send's, late.
                Ok(Some(stamp)) if (stamp.key.wrapping_sub(key) as i32) < 0 => {
                    queue.stamps = true;
                }
                Ok(Some(stamp)) => {
                    queue.stamps = true;
                    // Ahead of the count: the kernel numbered a send that
                    // failed (some versions do), or one made past this.
                    // Nothing was sent after this one, so it is this
                    // one's; count on from it.
                    queue.next = stamp.key.wrapping_add(1);
                    // Of the number expected, but from before the send:
                    // that of one made past this. This one's follows.
                    if let Some(local) = stamp.software_ns.and_then(|w| to_local(w, before_ns)) {
                        break Some(local);
                    }
                }
                Ok(None) | Err(_) => break None,
            }
        };
        if found.is_none() {
            if waits {
                queue.missed += 1;
                if queue.missed >= super::service::HEAL_AFTER {
                    queue.retry_at_ns =
                        Some(local_now_ns().saturating_add(super::service::RETRY_NS));
                }
            }
            return None;
        }
        queue.missed = 0;
        queue.retry_at_ns = None;
        found
    }

    #[cfg(not(target_os = "linux"))]
    fn kernel_stamp_within(
        &self,
        _: &UdpSocket,
        _: &mut Queue,
        _: u32,
        _: i64,
        _: Option<std::time::Duration>,
    ) -> Option<i64> {
        None
    }

    /// Counts a departure timed in software and used.
    pub(crate) fn note(&self, departure: Departure) {
        match departure {
            Departure::Kernel(_) => {
                self.kernel.fetch_add(1, Ordering::Relaxed);
                self.remember(None);
            }
            Departure::Between(before, after) | Departure::Missed(before, after) => {
                self.middle.fetch_add(1, Ordering::Relaxed);
                self.remember(Some(after.saturating_sub(before).max(0) / 2));
            }
        }
    }

    /// Counts a departure not used, for want of its stamp.
    pub(crate) fn note_dropped(&self) {
        self.dropped.fetch_add(1, Ordering::Relaxed);
    }

    /// Counts a departure the card stamped.
    pub(crate) fn note_card(&self) {
        self.card.fetch_add(1, Ordering::Relaxed);
        self.remember(None);
    }

    fn remember(&self, half_ns: Option<i64>) {
        let mut recent = recover(&self.recent);
        if recent.len() >= KEPT {
            recent.pop_front();
        }
        recent.push_back(half_ns);
    }

    pub(crate) fn status(&self) -> DepartureStamps {
        DepartureStamps {
            card: self.card.load(Ordering::Relaxed),
            kernel: self.kernel.load(Ordering::Relaxed),
            middle: self.middle.load(Ordering::Relaxed),
            uncertainty_ns: recover(&self.recent).iter().copied().flatten().max(),
            dropped: self.dropped.load(Ordering::Relaxed),
        }
    }

    /// For tests: every send call ends this much later, as when the
    /// sending thread loses the processor after its packet has left.
    #[cfg(any(all(test, target_os = "linux"), feature = "test-hooks"))]
    pub(crate) fn end_sends_late(&self, by_ns: i64) {
        self.late_for_test.store(by_ns, Ordering::Relaxed);
    }

    /// For tests: as on a driver that gives no stamps.
    #[cfg(any(all(test, target_os = "linux"), feature = "test-hooks"))]
    pub(crate) fn withhold_stamps(&self, withhold: bool) {
        self.unstamped_for_test.store(withhold, Ordering::Relaxed);
    }
}

/// How far before the send a kernel stamp may come out on the local clock,
/// for the two clocks not being read at one instant and the wall clock
/// being slewed: 50 µs. Earlier than that, the wall clock was stepped
/// between the stamp and its reading, and the stamp is of no use.
#[cfg(target_os = "linux")]
const EARLY_NS: i64 = 50_000;

/// A kernel stamp (wall clock) of a send begun at `before_ns`, on the local
/// clock: never before the send.
#[cfg(target_os = "linux")]
pub(crate) fn to_local(wall_ns: i64, before_ns: i64) -> Option<i64> {
    let local = crate::net::wall_stamp_to_local(wall_ns, &crate::net::read_clocks())?;
    (local >= before_ns.saturating_sub(EARLY_NS)).then_some(local.max(before_ns))
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    fn pair() -> (UdpSocket, UdpSocket) {
        let to = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let from = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        from.connect(to.local_addr().unwrap()).unwrap();
        (from, to)
    }

    /// Sends as the service does: what is used is counted.
    fn send(departures: &Departures, from: &UdpSocket) -> Departure {
        let left = departures.send(from, || from.send(&[0; 44])).unwrap();
        departures.note(left);
        left
    }

    /// The defect of 2026-12-22: a send call that ended late moved the
    /// departure by half as much. The kernel's stamp does not move.
    #[test]
    fn a_send_call_that_ends_late_does_not_move_the_departure() {
        let (from, _to) = pair();
        let departures = Departures::default();
        departures.ask(&from);
        departures.end_sends_late(5_000_000);
        for _ in 0..5 {
            let before = local_now_ns();
            let left = send(&departures, &from);
            let Departure::Kernel(left) = left else {
                panic!("loopback stamps departures: {left:?}");
            };
            // The middle would be 2.5 ms on.
            assert!(
                (0..2_000_000).contains(&(left - before)),
                "{}",
                left - before
            );
        }
        let status = departures.status();
        assert_eq!((status.kernel, status.middle), (5, 0));
        assert_eq!(status.uncertainty_ns, None);
    }

    #[test]
    fn without_a_stamp_the_middle_is_used_and_said() {
        let (from, _to) = pair();
        let departures = Departures::default();
        // Not asked for, as where the system has no such stamps.
        departures.end_sends_late(1_000_000);
        let left = send(&departures, &from);
        let Departure::Between(before, after) = left else {
            panic!("{left:?}");
        };
        assert!(after - before >= 1_000_000);
        let status = departures.status();
        assert_eq!((status.kernel, status.middle), (0, 1));
        assert_eq!(status.uncertainty_ns, Some((after - before) / 2));
    }

    #[test]
    fn a_driver_that_gives_no_stamps_is_not_waited_for_on_every_send() {
        let (from, _to) = pair();
        let departures = Departures::default();
        departures.ask(&from);
        departures.withhold_stamps(true);
        for _ in 0..super::super::service::HEAL_AFTER {
            send(&departures, &from);
        }
        assert!(recover(&departures.queue).retry_at_ns.is_some());
        // Tried again when the time comes, and used from then on.
        departures.withhold_stamps(false);
        recover(&departures.queue).retry_at_ns = Some(0);
        let left = send(&departures, &from);
        assert!(matches!(left, Departure::Kernel(_)), "{left:?}");
        assert_eq!(recover(&departures.queue).retry_at_ns, None);
        // The uncertainty is said until the last 64 are all stamped.
        assert!(departures.status().uncertainty_ns.is_some());
        for _ in 0..KEPT {
            send(&departures, &from);
        }
        assert_eq!(departures.status().uncertainty_ns, None);
    }

    #[test]
    fn a_failed_send_does_not_lose_the_count() {
        let (from, _to) = pair();
        let departures = Departures::default();
        departures.ask(&from);
        // Too long for a datagram: refused.
        assert!(departures
            .send(&from, || from.send(&vec![0; 70_000]))
            .is_err());
        // The kernel's count is ahead of ours, as after a failure it
        // numbered (some versions do): a send we do not know of, with its
        // stamp taken away.
        from.send(&[0; 44]).unwrap();
        let taken = super::super::linux::tx_stamp(&from, std::time::Duration::from_secs(1));
        assert_eq!(taken.unwrap().unwrap().key, 0);
        for _ in 0..3 {
            let left = send(&departures, &from);
            assert!(matches!(left, Departure::Kernel(_)), "{left:?}");
        }
        assert_eq!(recover(&departures.queue).next, 4);
    }

    #[test]
    fn a_stamp_from_before_the_send_is_refused() {
        let now = crate::net::read_clocks();
        assert_eq!(to_local(now.wall_ns - 1_000_000, now.local_ns()), None);
        assert_eq!(
            to_local(now.wall_ns - 10_000, now.local_ns()),
            Some(now.local_ns())
        );
    }

    /// Where stamps come and one does not, that one is said to be missing;
    /// after eight the driver is taken to have stopped.
    #[test]
    fn a_stamp_missing_among_others_is_told_from_a_driver_that_gives_none() {
        let (from, _to) = pair();
        let departures = Departures::default();
        departures.ask(&from);
        assert!(matches!(send(&departures, &from), Departure::Kernel(_)));
        departures.withhold_stamps(true);
        for n in 1..super::super::service::HEAL_AFTER {
            let left = send(&departures, &from);
            assert!(matches!(left, Departure::Missed(..)), "{n}: {left:?}");
        }
        for _ in 0..3 {
            assert!(matches!(send(&departures, &from), Departure::Between(..)));
        }
    }

    /// Eight sends on a driver that never stamps do not take 160 ms.
    #[test]
    fn a_driver_not_known_to_stamp_is_waited_for_only_briefly() {
        let (from, _to) = pair();
        let departures = Departures::default();
        departures.ask(&from);
        departures.withhold_stamps(true);
        let started = std::time::Instant::now();
        for _ in 0..super::super::service::HEAL_AFTER {
            assert!(matches!(send(&departures, &from), Departure::Between(..)));
        }
        let took = started.elapsed();
        assert!(
            took < 4 * super::super::service::TX_STAMP_TIMEOUT,
            "{took:?}"
        );
    }

    /// A datagram sent past the count, with its stamp still on the queue:
    /// the next send takes its own stamp, not that one, and counts on.
    #[test]
    fn a_datagram_sent_past_the_count_does_not_lose_it() {
        let (from, _to) = pair();
        let departures = Departures::default();
        departures.ask(&from);
        assert!(matches!(send(&departures, &from), Departure::Kernel(_)));
        from.send(&[0; 44]).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(5));
        for n in 0..5 {
            let before = local_now_ns();
            let left = send(&departures, &from);
            let Departure::Kernel(at) = left else {
                panic!("{n}: {left:?}");
            };
            assert!(
                at >= before,
                "{n}: another's stamp, {} ns early",
                before - at
            );
        }
        assert_eq!(departures.status().middle, 0);
    }
}
