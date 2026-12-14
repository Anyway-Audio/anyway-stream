// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Noticing that the network interface went away and came back.
//!
//! A multicast membership is joined on an interface, named by its
//! address. When the interface goes away (a USB or Thunderbolt adapter
//! unplugged, a driver reset, the address taken away), the system drops
//! the memberships it held: Linux leaves every group of a device that is
//! unregistered or loses its address, and macOS removes an interface's
//! multicast addresses with it. Nothing rejoins them when it comes back,
//! so a receive that was hearing a stream hears nothing from then on.
//!
//! So whatever keeps a membership watches whether the interface's address
//! is still among the system's ([`interface_present`]), at most once a
//! second ([`CHECK_NS`]): when it is gone, the group is left (a no-op if
//! the system already left it) and the owner told; when it is back, the
//! group is joined again and the owner told. A join that fails is tried
//! again at the next check.
//!
//! What this cannot see:
//!
//! - A cable pulled with the address kept (Linux keeps a static address
//!   on a device with no carrier; NetworkManager and macOS may or may not
//!   take it away): the memberships are kept too, and the stream comes
//!   back by itself when the cable does. Its gap is then counted lost.
//! - An interface that comes back with another address: the stream was
//!   joined on the old one, which is still gone. Start the session again.
//! - A loss and return between two checks (under a second).
//!
//! Only the address lists are read here (`getifaddrs`, through
//! `if-addrs`): no routing socket, no netlink. Not for a real-time thread
//! (the list is allocated); [`crate::send_session::SendSession`] learns
//! of it from its sends failing instead ([`is_gone`]).

use std::io;
use std::net::{Ipv4Addr, UdpSocket};
use std::sync::atomic::{AtomicU32, Ordering};

/// Least time between two looks at the system's addresses: 1 s.
pub const CHECK_NS: i64 = 1_000_000_000;

/// An interface address a test has taken away ([`set_away_for_test`]),
/// as its bits; 0 for none.
static AWAY_FOR_TEST: AtomicU32 = AtomicU32::new(0);

/// Whether `interface` is the address of an interface of this machine
/// now (loopback included). An unspecified address (any interface) is
/// always present. Reads the system's list of addresses: not for a
/// real-time thread.
pub fn interface_present(interface: Ipv4Addr) -> bool {
    if away_for_test(interface) {
        return false;
    }
    if interface.is_unspecified() {
        return true;
    }
    match if_addrs::get_if_addrs() {
        Ok(all) => all
            .iter()
            .any(|i| i.ip() == std::net::IpAddr::V4(interface)),
        // Cannot be told: taken to be there, as before this was watched.
        Err(_) => true,
    }
}

/// Whether a test has taken `interface` away. A few atomic loads: safe
/// on a real-time thread.
pub(crate) fn away_for_test(interface: Ipv4Addr) -> bool {
    let away = AWAY_FOR_TEST.load(Ordering::SeqCst);
    away != 0 && away == u32::from(interface)
}

/// For tests only, behind the `test-hooks` feature, not a stable
/// interface: from now on `interface` reads as gone
/// ([`interface_present`] false, and a send from it fails as a send from
/// a vanished interface does), until called again with `away` false. One
/// address at a time, for the whole process.
#[cfg(any(test, feature = "test-hooks"))]
#[doc(hidden)]
pub fn set_away_for_test(interface: Ipv4Addr, away: bool) {
    AWAY_FOR_TEST.store(
        if away { u32::from(interface) } else { 0 },
        Ordering::SeqCst,
    );
}

/// Whether a failed send or read says the interface or its address is
/// gone (`ENETDOWN`, `ENETUNREACH`, `EADDRNOTAVAIL`, `ENODEV`, `ENXIO`,
/// `EHOSTUNREACH`), not that one packet could not be sent. Which of these
/// a system gives for an unplugged adapter is not measured here.
pub fn is_gone(error: &io::Error) -> bool {
    #[cfg(unix)]
    {
        matches!(
            error.raw_os_error(),
            Some(
                libc::ENETDOWN
                    | libc::ENETUNREACH
                    | libc::EADDRNOTAVAIL
                    | libc::ENODEV
                    | libc::ENXIO
                    | libc::EHOSTUNREACH
            )
        )
    }
    #[cfg(not(unix))]
    {
        matches!(
            error.kind(),
            io::ErrorKind::AddrNotAvailable
                | io::ErrorKind::NetworkUnreachable
                | io::ErrorKind::NetworkDown
        )
    }
}

/// What a [`LinkWatch`] saw change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkChange {
    /// The interface's address is no longer the machine's.
    Gone,
    /// It is again.
    Back,
}

/// Watches whether one interface address is present, judging the
/// readings it is given. Pure: [`LinkWatch::observe`] takes a reading
/// (tests); [`LinkWatch::poll`] reads the system when a check is due.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LinkWatch {
    interface: Ipv4Addr,
    present: bool,
    next_check_ns: Option<i64>,
}

impl LinkWatch {
    /// Watching `interface`, taken to be present now.
    pub const fn new(interface: Ipv4Addr) -> Self {
        LinkWatch {
            interface,
            present: true,
            next_check_ns: None,
        }
    }

    /// The address watched.
    pub fn interface(&self) -> Ipv4Addr {
        self.interface
    }

    /// Whether it was present at the last look.
    pub fn present(&self) -> bool {
        self.present
    }

    /// A reading: whether the address is present now.
    pub fn observe(&mut self, present: bool) -> Option<LinkChange> {
        let change = match (self.present, present) {
            (true, false) => Some(LinkChange::Gone),
            (false, true) => Some(LinkChange::Back),
            _ => None,
        };
        self.present = present;
        change
    }

    /// Looks at the system's addresses if a check is due at local time
    /// `now_ns` (one at most every [`CHECK_NS`]).
    pub fn poll(&mut self, now_ns: i64) -> Option<LinkChange> {
        if self.next_check_ns.is_some_and(|due| now_ns < due) {
            return None;
        }
        self.next_check_ns = Some(now_ns + CHECK_NS);
        self.observe(interface_present(self.interface))
    }

    /// Looks again at the next poll, whenever it is (after a join that
    /// failed, say).
    pub fn check_soon(&mut self) {
        self.next_check_ns = None;
    }
}

/// A multicast membership kept on one interface: left when the interface
/// goes away, joined again when it comes back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Membership {
    group: Ipv4Addr,
    watch: LinkWatch,
    /// Whether the group is joined as far as this knows.
    joined: bool,
    /// Times it was joined again after the interface came back.
    rejoins: u64,
}

impl Membership {
    /// `group`, joined on `interface` already (as [`crate::net::open_receiver`]
    /// does).
    pub const fn joined(group: Ipv4Addr, interface: Ipv4Addr) -> Self {
        Membership {
            group,
            watch: LinkWatch::new(interface),
            joined: true,
            rejoins: 0,
        }
    }

    /// Whether the interface was there at the last look.
    pub fn present(&self) -> bool {
        self.watch.present()
    }

    /// Times the group was joined again.
    pub fn rejoins(&self) -> u64 {
        self.rejoins
    }

    /// Looks at the interface if a check is due, and keeps `socket`'s
    /// membership to match: says what changed. [`LinkChange::Back`] is
    /// said once the group is joined again; a join that fails is tried at
    /// the next check, and until then the interface counts as gone.
    pub fn poll(&mut self, socket: &UdpSocket, now_ns: i64) -> Option<LinkChange> {
        if !self.group.is_multicast() {
            return None;
        }
        let change = self.watch.poll(now_ns);
        self.follow(socket, change)
    }

    /// As [`Membership::poll`], with a reading given (tests).
    #[cfg(test)]
    fn observe(&mut self, socket: &UdpSocket, present: bool) -> Option<LinkChange> {
        let change = self.watch.observe(present);
        self.follow(socket, change)
    }

    fn follow(&mut self, socket: &UdpSocket, change: Option<LinkChange>) -> Option<LinkChange> {
        let interface = self.watch.interface();
        match change {
            Some(LinkChange::Gone) => {
                if self.joined {
                    // Mostly gone already: the system leaves with it.
                    let _ = socket.leave_multicast_v4(&self.group, &interface);
                    self.joined = false;
                }
                Some(LinkChange::Gone)
            }
            Some(LinkChange::Back) => {
                // Left first: a membership the system kept would make the
                // join fail with "address in use".
                let _ = socket.leave_multicast_v4(&self.group, &interface);
                match socket.join_multicast_v4(&self.group, &interface) {
                    Ok(()) => {
                        self.joined = true;
                        self.rejoins += 1;
                        Some(LinkChange::Back)
                    }
                    Err(_) => {
                        // Not yet: still gone, looked at again next time.
                        self.watch.observe(false);
                        None
                    }
                }
            }
            None => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_watch_says_each_change_once() {
        let mut watch = LinkWatch::new(Ipv4Addr::new(192, 0, 2, 1));
        assert_eq!(watch.observe(true), None);
        assert_eq!(watch.observe(false), Some(LinkChange::Gone));
        assert_eq!(watch.observe(false), None);
        assert_eq!(watch.observe(true), Some(LinkChange::Back));
        assert_eq!(watch.observe(true), None);
    }

    #[test]
    fn the_system_is_looked_at_once_a_second_at_most() {
        // An address no machine has: gone at the first look, and not
        // looked at again before a second has passed.
        let mut watch = LinkWatch::new(Ipv4Addr::new(192, 0, 2, 254));
        assert_eq!(watch.poll(0), Some(LinkChange::Gone));
        watch.present = true;
        assert_eq!(watch.poll(CHECK_NS - 1), None);
        assert_eq!(watch.poll(CHECK_NS), Some(LinkChange::Gone));
        watch.present = true;
        watch.check_soon();
        assert_eq!(watch.poll(CHECK_NS + 1), Some(LinkChange::Gone));
    }

    #[test]
    fn a_membership_is_left_while_away_and_joined_again_when_back() {
        // Loopback only, a group of the test's own, a time to live of 0.
        let group = Ipv4Addr::new(239, 255, 83, 201);
        let receiver = crate::net::open_receiver(group, 0, Ipv4Addr::LOCALHOST, false).unwrap();
        let port = receiver.local_addr().unwrap().port();
        let sender = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let options = socket2::SockRef::from(&sender);
        options.set_multicast_if_v4(&Ipv4Addr::LOCALHOST).unwrap();
        options.set_multicast_ttl_v4(0).unwrap();
        receiver
            .set_read_timeout(Some(std::time::Duration::from_millis(200)))
            .unwrap();
        let heard = |n: u8| {
            sender.send_to(&[n], (group, port)).unwrap();
            let mut buf = [0u8; 8];
            // Anything still queued from before is read first.
            loop {
                match receiver.recv(&mut buf) {
                    Ok(_) if buf[0] == n => return true,
                    Ok(_) => continue,
                    Err(_) => return false,
                }
            }
        };
        let mut membership = Membership::joined(group, Ipv4Addr::LOCALHOST);
        if !heard(1) {
            eprintln!("no multicast on loopback here: skipped");
            return;
        }
        assert_eq!(membership.observe(&receiver, false), Some(LinkChange::Gone));
        assert!(!membership.present());
        assert!(!heard(2), "left while away");
        assert_eq!(membership.observe(&receiver, true), Some(LinkChange::Back));
        assert!(heard(3), "joined again");
        assert_eq!(membership.rejoins(), 1);
        // A membership the system kept (a cable pulled, the address kept)
        // is joined again all the same.
        membership.observe(&receiver, false);
        receiver
            .join_multicast_v4(&group, &Ipv4Addr::LOCALHOST)
            .unwrap();
        assert_eq!(membership.observe(&receiver, true), Some(LinkChange::Back));
        assert!(heard(4));
    }

    #[test]
    fn loopback_and_any_are_present_and_errors_that_say_gone_are_told_apart() {
        assert!(interface_present(Ipv4Addr::LOCALHOST));
        assert!(interface_present(Ipv4Addr::UNSPECIFIED));
        #[cfg(unix)]
        {
            assert!(is_gone(&io::Error::from_raw_os_error(libc::ENETDOWN)));
            assert!(is_gone(&io::Error::from_raw_os_error(libc::EADDRNOTAVAIL)));
            assert!(!is_gone(&io::Error::from_raw_os_error(libc::ENOBUFS)));
            assert!(!is_gone(&io::Error::from_raw_os_error(libc::EAGAIN)));
        }
    }
}
