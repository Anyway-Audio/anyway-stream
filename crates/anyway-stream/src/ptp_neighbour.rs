// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Whether another PTP program runs on this computer (Linux): a socket on
//! the PTP event port, bound to no address, that is no service of ours.
//! What followers ask by unicast reaches one of such sockets only, so a
//! service of ours holds its own to its interface only where there is none.
//!
//! Every kernel lists its UDP sockets in `/proc/net/udp`, by port and inode
//! number, not by the interface they are bound to. The inodes of this
//! program's services are kept in a list; every other socket on the port is
//! a stranger's, wherever it listens, another program of ours included.

use std::net::UdpSocket;
use std::path::Path;
use std::sync::{Mutex, MutexGuard};

/// The inodes of the event sockets of this program's services.
static OURS: Mutex<Vec<u64>> = Mutex::new(Vec::new());

fn ours() -> MutexGuard<'static, Vec<u64>> {
    OURS.lock().unwrap_or_else(|e| e.into_inner())
}

/// How often a service looks: 5 s. It listens for longer before it serves.
pub(crate) const LOOK_NS: i64 = 5_000_000_000;

/// What a service believes of the looks it takes. Another program is
/// believed at once; none only after two looks in a row that found none: on
/// a computer with crowded sockets the list read may miss a socket (5 of 400
/// looks did).
#[derive(Debug, Default)]
pub(crate) struct TwoLooks {
    alone_before: bool,
}

impl TwoLooks {
    /// What one look says, `another` or not: `Some(answer)` when that is to
    /// be believed now, `None` when it waits for the next look.
    pub(crate) fn believe(&mut self, another: bool) -> Option<bool> {
        let before = std::mem::replace(&mut self.alone_before, !another);
        (another || before).then_some(another)
    }

    /// A look that could not be read: the run of looks starts again.
    pub(crate) fn unread(&mut self) {
        self.alone_before = false;
    }
}

/// A service's event socket among the computer's: in the list while this
/// lives.
#[derive(Debug)]
pub(crate) struct Neighbour {
    port: u16,
    inode: u64,
}

impl Drop for Neighbour {
    fn drop(&mut self) {
        ours().retain(|inode| *inode != self.inode);
    }
}

impl Neighbour {
    /// Lists `event` as one of ours. `None` where that cannot be told
    /// (elsewhere than on Linux).
    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub(crate) fn of(event: &UdpSocket) -> Option<Neighbour> {
        use std::os::unix::fs::MetadataExt;
        let port = event.local_addr().ok()?.port();
        let copy = std::os::fd::OwnedFd::from(event.try_clone().ok()?);
        let inode = std::fs::File::from(copy).metadata().ok()?.ino();
        ours().push(inode);
        Some(Neighbour { port, inode })
    }

    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    pub(crate) fn of(_event: &UdpSocket) -> Option<Neighbour> {
        None
    }

    /// Whether another PTP program runs on this computer now; `None` where
    /// it cannot be told (a container without `/proc`). Reads a list of
    /// the system's: not for a thread that sends or plays on time.
    pub(crate) fn another(&self) -> Option<bool> {
        // This thread's network namespace, not the program's first.
        self.another_in(Path::new("/proc/thread-self/net"))
    }

    fn another_in(&self, net: &Path) -> Option<bool> {
        let udp = std::fs::read_to_string(net.join("udp")).ok()?;
        self.another_of(&udp, &ours())
    }

    fn another_of(&self, udp: &str, ours: &[u64]) -> Option<bool> {
        // `sl local_address rem_address st queues timer retrnsmt uid timeout
        // inode ...`, the address and port in hexadecimal.
        let any = format!("00000000:{:04X}", self.port);
        let on_the_port: Vec<u64> = udp
            .lines()
            .filter_map(|line| {
                let mut words = line.split_whitespace().skip(1);
                (words.next()? == any).then(|| words.nth(7)?.parse().ok())?
            })
            .collect();
        // Not our own network namespace's list, if ours is not in it.
        if !on_the_port.contains(&self.inode) {
            return None;
        }
        Some(on_the_port.iter().any(|inode| !ours.contains(inode)))
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    fn on(address: Ipv4Addr, port: u16) -> UdpSocket {
        let socket = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::DGRAM, None);
        let socket = socket.unwrap();
        socket.set_reuse_address(true).unwrap();
        let address = std::net::SocketAddrV4::new(address, port);
        socket.bind(&address.into()).unwrap();
        socket.into()
    }

    #[test]
    fn a_socket_of_ours_is_told_from_a_strangers() {
        let any = Ipv4Addr::UNSPECIFIED;
        let event = on(any, 0);
        let port = event.local_addr().unwrap().port();
        let own = Neighbour::of(&event).unwrap();
        assert_eq!(own.another(), Some(false));
        // A second service of ours, and sockets on an address or a group.
        let second = on(any, port);
        let listed = Neighbour::of(&second).unwrap();
        let _others = [
            on(Ipv4Addr::LOCALHOST, port),
            on(Ipv4Addr::new(239, 255, 83, 227), port),
        ];
        assert_eq!(
            (own.another(), listed.another()),
            (Some(false), Some(false))
        );
        // Not listed, as another program's, it is a stranger.
        drop(listed);
        assert_eq!(own.another(), Some(true));
        drop(second);
        assert_eq!(own.another(), Some(false));
    }

    #[test]
    fn none_is_believed_only_after_two_looks_in_a_row() {
        let mut looks = TwoLooks::default();
        // One look that missed a socket: not believed.
        assert_eq!(looks.believe(false), None);
        assert_eq!(looks.believe(true), Some(true));
        // After another is seen, two looks again.
        assert_eq!(looks.believe(false), None);
        assert_eq!(looks.believe(false), Some(false));
        assert_eq!(looks.believe(false), Some(false));
        // A look that could not be read breaks the run.
        looks.unread();
        assert_eq!(looks.believe(false), None);
        assert_eq!(looks.believe(false), Some(false));
    }

    #[test]
    fn where_the_system_does_not_say_it_is_not_known() {
        let event = on(Ipv4Addr::UNSPECIFIED, 0);
        let own = Neighbour::of(&event).unwrap();
        assert_eq!(own.another_in(Path::new("/nonexistent")), None);
        // Another namespace's list.
        assert_eq!(own.another_of("  sl  local_address\n", &[]), None);
    }

    #[test]
    fn the_systems_lists_are_read_as_they_are_written() {
        let own = Neighbour {
            port: 319,
            inode: 8101,
        };
        let line = |address: &str, inode: u32| {
            format!(
                " 2207: {address} 00000000:0000 07 00000000:00000000 00:00000000 00000000  \
                 1000        0 {inode} 2 0000000000000000 0\n"
            )
        };
        let head = "   sl  local_address rem_address   st tx_queue rx_queue tr tm->when \
                    retrnsmt   uid  timeout inode ref pointer drops\n";
        let list = head.to_string() + &line("00000000:013F", 8101) + &line("00000000:0140", 9);
        assert_eq!(own.another_of(&list, &[8101]), Some(false));
        let list = list + &line("0100007F:013F", 10) + &line("00000000:013F", 77);
        assert_eq!(own.another_of(&list, &[8101]), Some(true));
        assert_eq!(own.another_of(&list, &[8101, 77]), Some(false));
    }
}
