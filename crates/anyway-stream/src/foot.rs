// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! A computer's foot in a network: one interface, and sockets held to it.
//!
//! A computer that stands in two networks must not mix them up, also where
//! both use the same addresses. Its ordinary sockets go by addresses, and
//! the system's routing table decides where they send. A socket of a
//! [`Foot`] is held to the interface itself: it is given only what comes in
//! there, and what it sends leaves there.
//!
//! Linux only so far (`SO_BINDTOIFINDEX`: without rights from Linux 5.7).
//! Elsewhere a foot can be looked up, and its sockets are refused with
//! [`std::io::ErrorKind::Unsupported`].

use std::io;
use std::net::{Ipv4Addr, SocketAddrV4, TcpStream, UdpSocket};
use std::time::Duration;

use socket2::{Domain, Protocol, SockAddr, SockRef, Socket, Type};

use crate::net::{self, LinkKind};

/// What is said where the sockets of a foot are not to be had.
pub const LINUX_SO_FAR: &str = "joining two networks works on Linux so far";

/// One interface of this computer, as found by its address. More fields may
/// come.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Foot {
    /// The address it was found by.
    pub address: Ipv4Addr,
    /// That address's netmask.
    pub netmask: Ipv4Addr,
    /// The system's index of the interface: another one when the interface is
    /// made again.
    pub index: u32,
    /// Its name.
    pub name: String,
}

impl Foot {
    /// The interface that holds `address` now. Fails with
    /// [`io::ErrorKind::NotFound`] when none does.
    pub fn at(address: Ipv4Addr) -> io::Result<Foot> {
        Foot::all()?
            .into_iter()
            .find(|foot| foot.address == address)
            .ok_or_else(|| {
                let message = format!("no interface has the address {address}");
                io::Error::new(io::ErrorKind::NotFound, message)
            })
    }

    /// All this computer has now, one for each address. It may wait for the
    /// system, which lists no interface while a driver holds it up.
    pub(crate) fn all() -> io::Result<Vec<Foot>> {
        let one = |interface: if_addrs::Interface| match interface.addr {
            if_addrs::IfAddr::V4(v4) => Some(Foot {
                address: v4.ip,
                netmask: v4.netmask,
                index: interface.index?,
                name: interface.name,
            }),
            if_addrs::IfAddr::V6(_) => None,
        };
        let all = if_addrs::get_if_addrs()?;
        Ok(all.into_iter().filter_map(one).collect())
    }

    /// Whether `address` is on this foot's subnet.
    pub fn holds(&self, address: Ipv4Addr) -> bool {
        let mask = u32::from(self.netmask);
        mask != 0 && u32::from(address) & mask == u32::from(self.address) & mask
    }

    /// Whether the two feet's subnets overlap: then addresses do not tell
    /// the two networks apart, and they cannot be joined.
    pub fn same_subnet(&self, other: &Foot) -> bool {
        self.holds(other.address) || other.holds(self.address)
    }

    /// Which of `feet`, those there are now, is this one: the one with its
    /// address, or if none has it the one on the same interface in the same
    /// subnet, as when a DHCP server gave another address there.
    pub(crate) fn among(&self, feet: &[Foot]) -> Option<Foot> {
        let same = |foot: &&Foot| foot.address == self.address;
        let subnet = |foot: &Foot| (foot.address & foot.netmask, foot.netmask);
        let moved = |foot: &&Foot| foot.name == self.name && subnet(foot) == subnet(self);
        let mut found = feet.iter().find(same);
        found = found.or_else(|| feet.iter().find(moved));
        found.cloned()
    }

    /// The kind of link it is on.
    pub fn link_kind(&self) -> LinkKind {
        net::link_kind(self.address)
    }

    /// Holds `socket` to this interface, or says why it cannot be.
    fn hold(&self, socket: &Socket) -> io::Result<()> {
        if !cfg!(any(target_os = "linux", target_os = "android")) {
            return Err(io::Error::new(io::ErrorKind::Unsupported, LINUX_SO_FAR));
        }
        if net::hold_to_interface(socket, self.index) {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        let message = format!(
            "a socket could not be held to {}: {error} (this needs Linux 5.7, or the \
             right CAP_NET_RAW before it)",
            self.name
        );
        Err(io::Error::new(error.kind(), message))
    }

    /// Connects to `to` through this interface, whatever the routing table
    /// says: of two devices with one address in two networks, the one in this
    /// network.
    pub fn connect(&self, to: SocketAddrV4, timeout: Duration) -> io::Result<TcpStream> {
        let socket = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP))?;
        self.hold(&socket)?;
        socket.connect_timeout(&SockAddr::from(to), timeout)?;
        Ok(socket.into())
    }

    /// A socket on `group` and `port`, held to this interface and bound to the
    /// group alone, so that it takes no unicast from another program. It can
    /// send from the port.
    ///
    /// It shares the port with the sockets of other networks, and says of
    /// each datagram when it came, by which interface and to whom.
    pub(crate) fn open(&self, group: Ipv4Addr, port: u16) -> io::Result<UdpSocket> {
        self.open_at(group, port)
    }

    /// As [`Foot::open`], but for what is sent to this computer's own address
    /// here, and not to a group. It takes that from every other program that
    /// listens on the port for all interfaces, so it is only for a time in
    /// which this program has to answer.
    pub(crate) fn open_unicast(&self, port: u16) -> io::Result<UdpSocket> {
        self.open_at(Ipv4Addr::UNSPECIFIED, port)
    }

    fn open_at(&self, address: Ipv4Addr, port: u16) -> io::Result<UdpSocket> {
        let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
        socket.set_reuse_address(true)?;
        net::set_multicast_all(&socket, false);
        // Before the bind: from then on datagrams are queued.
        self.hold(&socket)?;
        socket.bind(&SockAddr::from(SocketAddrV4::new(address, port)))?;
        if address.is_multicast() {
            let by_index = socket2::InterfaceIndexOrAddress::Index(self.index);
            socket.join_multicast_v4_n(&address, &by_index)?;
        }
        let _ = socket.set_recv_buffer_size(1 << 20);
        socket.set_read_timeout(Some(Duration::from_millis(50)))?;
        let socket: UdpSocket = socket.into();
        net::enable_destination_address(&socket);
        net::enable_rx_timestamps(&socket);
        Ok(socket)
    }

    /// Sets a socket of [`Foot::open`] to send here: multicast and unicast
    /// with a time to live of 1, marked with `dscp`. Other programs of this
    /// computer hear what goes to a group, and so does the socket itself.
    /// Gives the warning, if the marking was refused.
    pub(crate) fn send_from(&self, socket: &UdpSocket, dscp: u8) -> io::Result<Option<String>> {
        let socket = SockRef::from(socket);
        let warning = net::configure_sending(&socket, self.address, 1, dscp)?;
        socket.set_ttl_v4(1)?;
        Ok(warning)
    }

    /// Sends a datagram now or not at all: an interface that takes nothing
    /// more fails with [`io::ErrorKind::WouldBlock`] and keeps nobody waiting.
    pub(crate) fn send_now(
        socket: &UdpSocket,
        bytes: &[u8],
        to: SocketAddrV4,
    ) -> io::Result<usize> {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let flags = libc::MSG_DONTWAIT;
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        let flags = 0;
        SockRef::from(socket).send_to_with_flags(bytes, &SockAddr::from(to), flags)
    }

    /// What the system says of this interface now.
    pub(crate) fn state(&self) -> FootState {
        interface_state(&self.name)
    }
}

/// An interface's state, read by its name. Cheap: two system calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(any(target_os = "linux", target_os = "android")), allow(dead_code))]
pub(crate) enum FootState {
    /// No interface has the name.
    Absent,
    /// Turned off, or without a cable. Its index.
    Down(u32),
    /// Turned on, with a cable. Its index.
    Up(u32),
    /// The system does not say.
    Unknown,
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn interface_state(name: &str) -> FootState {
    use std::os::fd::AsRawFd;
    let Ok(socket) = Socket::new(Domain::IPV4, Type::DGRAM, None) else {
        return FootState::Unknown;
    };
    // SAFETY: an all-zero ifreq is valid.
    let mut request: libc::ifreq = unsafe { std::mem::zeroed() };
    if name.len() >= request.ifr_name.len() {
        return FootState::Unknown;
    }
    for (to, from) in request.ifr_name.iter_mut().zip(name.bytes()) {
        *to = from as libc::c_char;
    }
    let mut ask = |what| {
        // SAFETY: a live socket and an ifreq that names an interface, which
        // both requests read and write within.
        match unsafe { libc::ioctl(socket.as_raw_fd(), what as _, &mut request) } {
            0 => Ok(request.ifr_ifru),
            _ => Err(io::Error::last_os_error().raw_os_error()),
        }
    };
    let index = match ask(libc::SIOCGIFINDEX) {
        // SAFETY: SIOCGIFINDEX answered, so the index is what is set.
        Ok(answer) => unsafe { answer.ifru_ifindex as u32 },
        Err(Some(libc::ENODEV | libc::ENXIO)) => return FootState::Absent,
        Err(_) => return FootState::Unknown,
    };
    match ask(libc::SIOCGIFFLAGS) {
        Ok(answer) => {
            // SAFETY: SIOCGIFFLAGS answered, so the flags are what is set.
            let flags = i32::from(unsafe { answer.ifru_flags });
            let both = libc::IFF_UP | libc::IFF_RUNNING;
            if flags & both == both {
                FootState::Up(index)
            } else {
                FootState::Down(index)
            }
        }
        Err(_) => FootState::Absent,
    }
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn interface_state(_name: &str) -> FootState {
    FootState::Unknown
}

#[cfg(test)]
mod tests {
    use super::*;

    fn foot(address: [u8; 4], netmask: [u8; 4]) -> Foot {
        Foot {
            address: address.into(),
            netmask: netmask.into(),
            index: 7,
            name: "net-a".to_string(),
        }
    }

    #[test]
    fn two_feet_in_one_subnet_are_told() {
        let a = foot([192, 0, 2, 5], [255, 255, 255, 0]);
        assert!(a.same_subnet(&foot([192, 0, 2, 200], [255, 255, 255, 0])));
        // One within the other, whichever is asked.
        let wide = foot([192, 0, 9, 1], [255, 255, 0, 0]);
        assert!(a.same_subnet(&wide) && wide.same_subnet(&a));
        assert!(!a.same_subnet(&foot([198, 51, 100, 5], [255, 255, 255, 0])));
        // A netmask of 0.0.0.0 says nothing of the link.
        assert!(!foot([192, 0, 2, 5], [0; 4]).holds(Ipv4Addr::new(192, 0, 2, 6)));
    }

    #[test]
    fn another_address_in_its_subnet_is_the_same_foot() {
        let was = foot([192, 0, 2, 5], [255, 255, 255, 0]);
        let moved = foot([192, 0, 2, 77], [255, 255, 255, 0]);
        let elsewhere = foot([198, 51, 100, 5], [255, 255, 255, 0]);
        let mut other = foot([192, 0, 2, 78], [255, 255, 255, 0]);
        other.name = "net-b".to_string();
        let all = [other.clone(), elsewhere.clone(), moved.clone()];
        assert_eq!(was.among(&all), Some(moved.clone()));
        assert_eq!(was.among(&[moved, was.clone()]), Some(was.clone()));
        // A part of it is another subnet.
        let part = foot([192, 0, 2, 130], [255, 255, 255, 128]);
        assert_eq!(was.among(&[other, elsewhere, part]), None);
    }

    #[test]
    fn an_address_nobody_holds_has_no_foot() {
        let error = Foot::at(Ipv4Addr::new(203, 0, 113, 77)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_loopback_interface_is_found_and_is_up() {
        let foot = Foot::at(Ipv4Addr::LOCALHOST).unwrap();
        assert_eq!(foot.state(), FootState::Up(foot.index));
        assert_eq!(interface_state("no-such-one"), FootState::Absent);
    }

    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    #[test]
    fn elsewhere_than_on_linux_its_sockets_are_refused_in_words() {
        let foot = Foot::at(Ipv4Addr::LOCALHOST).unwrap();
        let group = Ipv4Addr::new(239, 255, 83, 227);
        let error = foot.open(group, 0).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        assert_eq!(error.to_string(), LINUX_SO_FAR);
    }
}
