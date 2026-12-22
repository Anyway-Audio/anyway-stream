// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The kernel's own software stamps of departures
//! (`SOF_TIMESTAMPING_TX_SOFTWARE`), for a clock without a card's stamps.
//!
//! The network driver takes the stamp as it hands the packet to the card,
//! so neither the length of the send call nor a thread put aside inside it
//! is in the departure time. That matters most to a follower: the path
//! delay is the least of the last few measured, and a departure stamped
//! late by the program makes one measurement too short, which the least
//! then keeps. On a busy machine (2026-12-22, network namespaces) the path
//! delay so read 0 to 13 µs on a link of 21 µs.
//!
//! The stamp comes back on the socket's error queue, on the wall clock,
//! and is brought to the local clock as an arrival's is
//! ([`crate::net::wall_stamp_to_local`]). A driver that says it does not
//! stamp departures, or stops, leaves the program's own reading around the
//! send in use, as before.

use std::net::UdpSocket;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use super::service::{HEAL_AFTER, RETRY_NS, TX_STAMP_TIMEOUT};
use super::TxKeys;

/// How far outside the send (before it) a converted stamp may lie and
/// still be believed: twice the error of a reading of both clocks at its
/// widest accepted ([`crate::net::TIGHT_READING_NS`]). Further off, the
/// wall clock was stepped between the two.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const SLACK_NS: i64 = crate::net::TIGHT_READING_NS;

/// How one departure is to be timed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Departure {
    /// The kernel's stamp, on the local clock.
    Stamped(i64),
    /// No stamp is to be had now: the program's readings around the send.
    Unstamped,
    /// Stamps come on this socket, but this one's did not in time.
    Missed,
}

#[derive(Debug, Default)]
struct State {
    keys: TxKeys,
    missed_in_a_row: u32,
    /// Not asked for until then (local time), after [`HEAL_AFTER`] misses.
    off_until: Option<i64>,
    /// The numbering is to be started afresh before the next send.
    renumber: bool,
}

/// The kernel's departure stamps on one event socket.
#[derive(Debug, Default)]
pub(crate) struct KernelDepartures {
    state: Mutex<State>,
    stamped: AtomicU64,
    missed: AtomicU64,
}

impl KernelDepartures {
    /// Asks for the stamps on `socket`, which sends on the interface
    /// holding `interface`; `None` where the driver does not say it gives
    /// them, or the system refuses.
    #[cfg(target_os = "linux")]
    pub(crate) fn start(interface: std::net::Ipv4Addr, socket: &UdpSocket) -> Option<Self> {
        let name = super::linux::interface_name(interface)?;
        let caps = super::linux::capabilities(&name).ok()?;
        if caps.so_timestamping & super::SOF_TX_SOFTWARE == 0 {
            return None;
        }
        super::linux::number_departures(socket).ok()?;
        Some(Self::default())
    }

    #[cfg(not(target_os = "linux"))]
    pub(crate) fn start(_interface: std::net::Ipv4Addr, _socket: &UdpSocket) -> Option<Self> {
        None
    }

    /// Departures stamped by the kernel, and those whose stamp never came.
    pub(crate) fn counts(&self) -> (u64, u64) {
        (
            self.stamped.load(Ordering::Relaxed),
            self.missed.load(Ordering::Relaxed),
        )
    }

    /// Sends one datagram on `socket` with `send` and says when it left.
    /// `wanted` is false for one whose departure nobody asks for. Every
    /// send on the socket must go through here, as the kernel numbers them
    /// all. `Err` is the send's own error.
    pub(crate) fn send(
        &self,
        socket: &UdpSocket,
        kind: u8,
        sequence: u16,
        wanted: bool,
        send: impl FnOnce() -> std::io::Result<()>,
    ) -> std::io::Result<Departure> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.renumber {
            // The kernel may or may not have counted a send that failed.
            state.renumber = !renumber(socket);
            state.keys = TxKeys::default();
        }
        let before = crate::net::local_now_ns();
        if let Err(error) = send() {
            state.renumber = true;
            return Err(error);
        }
        let key = state.keys.sent(kind, sequence, wanted);
        let off = state.renumber || state.off_until.is_some_and(|until| before < until);
        if !wanted || off {
            drain(socket, &mut state.keys);
            return Ok(Departure::Unstamped);
        }
        let found = wait(socket, &mut state.keys, key, before);
        Ok(self.judge(&mut state, found, before))
    }

    /// What a stamp that came (`found`) or did not means, for a send begun
    /// at `before`.
    fn judge(&self, state: &mut State, found: Option<i64>, before: i64) -> Departure {
        match found {
            Some(at) => {
                state.missed_in_a_row = 0;
                state.off_until = None;
                self.stamped.fetch_add(1, Ordering::Relaxed);
                Departure::Stamped(at.max(before))
            }
            None => {
                self.missed.fetch_add(1, Ordering::Relaxed);
                state.missed_in_a_row += 1;
                // One try after a rest is enough to rest again.
                if state.missed_in_a_row >= HEAL_AFTER || state.off_until.is_some() {
                    state.missed_in_a_row = 0;
                    state.off_until = Some(before.saturating_add(RETRY_NS));
                    state.renumber = true;
                    return Departure::Unstamped;
                }
                Departure::Missed
            }
        }
    }
}

/// The stamp of departure `key`, sent from local time `before` on, brought
/// to the local clock; `None` when it does not come in time or cannot be
/// this send's.
#[cfg(target_os = "linux")]
fn wait(socket: &UdpSocket, keys: &mut TxKeys, key: u32, before: i64) -> Option<i64> {
    let deadline = std::time::Instant::now() + TX_STAMP_TIMEOUT;
    loop {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        match super::linux::tx_stamp(socket, left) {
            Ok(Some(stamp)) if stamp.key == key => {
                keys.stamped(key);
                return on_local_clock(stamp.software_ns?, &crate::net::read_clocks(), before);
            }
            // An older departure's, late: passed over.
            Ok(Some(stamp)) => {
                keys.stamped(stamp.key);
            }
            Ok(None) | Err(_) => {
                keys.give_up(key);
                return None;
            }
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn wait(_socket: &UdpSocket, keys: &mut TxKeys, key: u32, _before: i64) -> Option<i64> {
    keys.give_up(key);
    None
}

/// A departure's stamp on the wall clock (`wall_ns`), on the local clock,
/// from both read just after; `None` when it falls before the send began:
/// the wall clock was stepped in between.
#[cfg(target_os = "linux")]
fn on_local_clock(wall_ns: i64, reading: &crate::net::ClockReading, before: i64) -> Option<i64> {
    crate::net::wall_stamp_to_local(wall_ns, reading).filter(|&at| at >= before - SLACK_NS)
}

fn drain(socket: &UdpSocket, keys: &mut TxKeys) {
    #[cfg(target_os = "linux")]
    while let Ok(Some(stamp)) = super::linux::tx_stamp(socket, std::time::Duration::ZERO) {
        keys.stamped(stamp.key);
    }
    #[cfg(not(target_os = "linux"))]
    let _ = (socket, keys);
}

/// Starts the kernel's numbering of `socket`'s departures afresh from 0,
/// what waits on the error queue discarded.
fn renumber(socket: &UdpSocket) -> bool {
    drain(socket, &mut TxKeys::default());
    #[cfg(target_os = "linux")]
    return super::linux::number_departures(socket).is_ok();
    #[cfg(not(target_os = "linux"))]
    false
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::net::ClockReading;
    use std::net::Ipv4Addr;

    fn pair() -> (UdpSocket, UdpSocket) {
        let to = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let from = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        from.connect(to.local_addr().unwrap()).unwrap();
        (from, to)
    }

    #[test]
    fn a_departure_is_the_kernels_stamp_inside_the_send() {
        let (socket, _to) = pair();
        let departures = KernelDepartures::start(Ipv4Addr::LOCALHOST, &socket).unwrap();
        for sequence in 0..20 {
            let before = crate::net::local_now_ns();
            let mut after = 0;
            let left = departures
                .send(&socket, 1, sequence, true, || {
                    socket.send(&[1; 44])?;
                    after = crate::net::local_now_ns();
                    // A thread put aside before it read the clock again:
                    // the middle of the call would be 1 ms late.
                    std::thread::sleep(std::time::Duration::from_millis(2));
                    Ok(())
                })
                .unwrap();
            let Departure::Stamped(at) = left else {
                panic!("{left:?}")
            };
            assert!(
                at >= before && at <= after + SLACK_NS,
                "{before} {at} {after}"
            );
        }
        assert_eq!(departures.counts(), (20, 0));
    }

    #[test]
    fn sends_nobody_asks_about_do_not_shift_the_numbering() {
        let (socket, _to) = pair();
        let departures = KernelDepartures::start(Ipv4Addr::LOCALHOST, &socket).unwrap();
        for sequence in 0..6 {
            let wanted = sequence % 3 == 0;
            let left = departures
                .send(&socket, 0, sequence, wanted, || {
                    socket.send(&[0; 44]).map(|_| ())
                })
                .unwrap();
            assert_eq!(matches!(left, Departure::Stamped(_)), wanted, "{left:?}");
        }
    }

    #[test]
    fn after_a_send_that_failed_the_numbering_starts_afresh() {
        let (socket, _to) = pair();
        let departures = KernelDepartures::start(Ipv4Addr::LOCALHOST, &socket).unwrap();
        let send = |fail: bool| {
            departures.send(&socket, 1, 1, true, || {
                if fail {
                    // Counted by the kernel, and said to have failed.
                    socket.send(&[1; 44])?;
                    return Err(std::io::Error::other("the link went"));
                }
                socket.send(&[1; 44]).map(|_| ())
            })
        };
        assert!(matches!(send(false), Ok(Departure::Stamped(_))));
        assert!(send(true).is_err());
        assert!(matches!(send(false), Ok(Departure::Stamped(_))));
        assert!(matches!(send(false), Ok(Departure::Stamped(_))));
    }

    #[test]
    fn stamps_that_stop_coming_are_not_waited_for_and_are_tried_again_later() {
        let departures = KernelDepartures::default();
        let mut state = State::default();
        for _ in 1..HEAL_AFTER {
            assert_eq!(departures.judge(&mut state, None, 5), Departure::Missed);
        }
        assert_eq!(departures.judge(&mut state, None, 5), Departure::Unstamped);
        assert_eq!(state.off_until, Some(5 + RETRY_NS));
        // The try after the rest fails: another rest at once.
        let later = 6 + RETRY_NS;
        assert_eq!(
            departures.judge(&mut state, None, later),
            Departure::Unstamped
        );
        assert_eq!(state.off_until, Some(later + RETRY_NS));
        // And works: stamps again.
        assert_eq!(
            departures.judge(&mut state, Some(90), 80),
            Departure::Stamped(90)
        );
        assert_eq!((state.off_until, state.missed_in_a_row), (None, 0));
    }

    #[test]
    fn a_stamp_across_a_step_of_the_wall_clock_is_not_believed() {
        let reading = ClockReading {
            local_before_ns: 1_000_000,
            wall_ns: 50_000_000,
            local_after_ns: 1_000_100,
        };
        // Left 10 µs before the reading.
        assert_eq!(on_local_clock(49_990_000, &reading, 985_000), Some(990_050));
        // The wall clock stepped 5 ms on since: it seems to have left
        // before the send began.
        assert_eq!(on_local_clock(44_990_000, &reading, 985_000), None);
        // Stepped back: it seems to leave in the future.
        assert_eq!(on_local_clock(55_000_000, &reading, 985_000), None);
    }
}
